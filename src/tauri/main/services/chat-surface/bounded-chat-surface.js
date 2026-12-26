// @ts-check

import {
    captureMeasurementAnchor,
    createBoundedProjectionLayout,
    createRuntimeDemand,
    hasSameDomLayout,
} from '../../kernel/chat-surface/projection-layout.js';
import {
    CHAT_VIRTUAL_MAX_VIEWPORT_ITEMS,
    computeInitialMaterializationCandidates,
} from '../../kernel/chat-surface/virtualization-config.js';
import { createBoundedTailFollow } from './bounded-tail-follow.js';
import { observeThemeLayout } from '../../adapters/chat-surface/theme-layout.js';
import { errorWithCause } from './fault-authority.js';

/**
 * Policy service for a `V ∪ T` chat. TanStack supplies geometry; the core
 * controller remains the only owner of message roots and participant leases.
 *
 * @param {{
 *   controller: ReturnType<import('./chat-surface-controller.js').createChatSurfaceController>;
 *   domAdapter: ReturnType<import('../../adapters/chat-surface/chat-dom-adapter.js').createChatDomAdapter>;
 *   getMessages: () => any[];
 *   createVirtualAdapter: (input: {
 *     root: HTMLElement;
 *     scrollToFn: import('@tanstack/virtual-core').VirtualizerOptions<HTMLElement, HTMLElement>['scrollToFn'];
 *     readProgrammaticScroll: () => Readonly<{ top: number | null; seq: number }>;
 *     onGeometryChange: (change: { scrolling: boolean; programmatic: boolean }) => void;
 *     onScrollOffsetChange: (change: { offset: number; previousOffset: number | null; scrolling: boolean; programmatic: boolean; atEnd: boolean; domDistanceFromEnd: number }) => void;
 *   }) => ReturnType<import('../../adapters/chat-surface/tanstack-virtual-adapter.js').createTanStackVirtualAdapter>;
 *   onProjectionCommitted: (messageIds: readonly number[]) => void;
 *   onFault: (error: Error) => void;
 * }} deps
 */
export function createBoundedChatSurface({
    controller,
    domAdapter,
    getMessages,
    createVirtualAdapter,
    onProjectionCommitted,
    onFault,
}) {
    if (!controller || !domAdapter || typeof getMessages !== 'function'
        || typeof createVirtualAdapter !== 'function'
        || typeof onProjectionCommitted !== 'function'
        || typeof onFault !== 'function') {
        throw new TypeError('Bounded ChatSurface requires controller, DOM, messages and fault dependencies');
    }

    /** @type {'inactive' | 'bootstrapping' | 'settled' | 'gesture-scrolling' | 'jumping' | 'faulted' | 'disposed'} */
    let state = 'inactive';
    /** @type {any} */
    let layout = null;
    /** @type {{ scrolling: boolean; programmatic: boolean } | null} */
    let pendingGeometry = null;
    /** @type {number | null} */
    let scheduledCommit = null;
    let committing = false;
    let projectionHeld = false;
    let projectionDeferred = false;
    let runtimeSuspended = false;
    let measurementRefreshPending = false;
    /** @type {number[]} */
    let runtimeDemand = [];
    const isInteractiveState = () => !committing && state !== 'inactive' && state !== 'bootstrapping' && state !== 'jumping' && state !== 'faulted' && state !== 'disposed';

    const virtual = createVirtualAdapter({
        root: domAdapter.root,
        scrollToFn: controller.scroll.virtualScrollTo,
        readProgrammaticScroll: controller.scroll.readProgrammaticScroll,
        onGeometryChange(change) {
            pendingGeometry = change;
            if (!isInteractiveState()) return;
            // During a theme reflow both DOM and virtual measurements can be
            // off the bottom. Only gestures and offset changes express intent.
            if (!change.programmatic && change.scrolling) state = 'gesture-scrolling';
            scheduleGeometryCommit();
        },
        onScrollOffsetChange(change) {
            if (isInteractiveState()) tailFollow.onScrollOffsetChange(change);
        },
    });

    const tailFollow = createBoundedTailFollow({
        root: domAdapter.root,
        isActive: () => state !== 'inactive' && state !== 'disposed' && state !== 'faulted',
        isAtEnd: () => virtual.isAtEnd(),
        onEnabledChange: enabled => virtual.setTailFollowEnabled(enabled),
    });

    /** @type {(() => void) | null} */
    let stopObservingTheme = null;
    function stopGeometryTracking() {
        stopObservingTheme?.();
        stopObservingTheme = null;
        if (scheduledCommit !== null) cancelAnimationFrame(scheduledCommit);
        scheduledCommit = null;
        pendingGeometry = null;
    }

    function assertOperational() {
        if (state === 'disposed') throw new Error('Bounded ChatSurface is disposed');
        const fault = controller.getFault();
        if (fault) throw errorWithCause('Bounded ChatSurface is faulted', fault);
    }

    /** @param {Error} error */
    function acceptControllerFault(error) {
        const wasActive = state !== 'inactive';
        state = 'faulted';
        stopGeometryTracking();
        domAdapter.root.removeAttribute('data-tt-chat-bootstrap');
        if (wasActive) onFault(error);
    }

    const unsubscribeFault = controller.subscribeFault(acceptControllerFault);
    /** @param {unknown} error */
    const fail = error => controller.fault(error);

    /** @param {ReturnType<typeof virtual.geometry>} geometry */
    function layoutFromGeometry(geometry) {
        return createBoundedProjectionLayout({
            count: geometry.count,
            viewportItems: geometry.viewportItems,
            projectedItems: geometry.projectedItems,
            paddingStart: geometry.metrics.paddingStart,
            gap: geometry.metrics.gap,
            maxViewportItems: CHAT_VIRTUAL_MAX_VIEWPORT_ITEMS,
        });
    }

    /** @param {number} messageCount */
    function materializationCandidates(messageCount) {
        return computeInitialMaterializationCandidates(messageCount, domAdapter.root.clientHeight);
    }

    /** @param {boolean} [extraSuspended] */
    function applyRuntimeDemand(extraSuspended = false) {
        controller.setRuntimeDemand({
            messageIds: runtimeDemand,
            suspended: Boolean(extraSuspended || runtimeSuspended || projectionHeld),
        });
    }

    function reconcileRuntimeDemand() {
        if (state === 'inactive' || state === 'disposed' || state === 'faulted' || committing || controller.getFault()) {
            return;
        }
        applyRuntimeDemand(state === 'gesture-scrolling');
    }

    /** @param {any} nextLayout @param {ReturnType<typeof virtual.geometry>} geometry @param {boolean} suspended @param {boolean} [onlyUnmeasured] */
    function finishProjection(nextLayout, geometry, suspended, onlyUnmeasured = false) {
        domAdapter.commitBoundedLayout(nextLayout);
        layout = nextLayout;
        onProjectionCommitted(nextLayout.projection.indices);
        const measuredGeometry = virtual.measure(domAdapter.directMessages(), { onlyUnmeasured });
        runtimeDemand = createRuntimeDemand(
            measuredGeometry.count === geometry.count ? measuredGeometry : geometry,
            virtual.viewportHeight(),
        );
        applyRuntimeDemand(suspended);
    }

    /** @param {{ replaceMessageIds?: number[]; materializeOptionsByMessageId?: Map<number, any>; skipUnchanged?: boolean; onlyUnmeasured?: boolean; skipMetricsRefresh?: boolean }} [options] */
    function commitCurrentGeometry({ replaceMessageIds = [], materializeOptionsByMessageId = new Map(), skipUnchanged = false, onlyUnmeasured = false, skipMetricsRefresh = false } = {}) {
        assertOperational();
        if (!skipMetricsRefresh) {
            virtual.refreshMetrics();
        }
        const geometry = virtual.geometry();
        const nextLayout = layoutFromGeometry(geometry);
        if (skipUnchanged && hasSameDomLayout(layout, nextLayout)) {
            layout = nextLayout;
            runtimeDemand = createRuntimeDemand(geometry, virtual.viewportHeight());
            applyRuntimeDemand(false);
            return nextLayout;
        }
        controller.project({
            indices: nextLayout.projection.indices.slice(),
            replaceMessageIds,
            materializeOptionsByMessageId,
        });
        finishProjection(nextLayout, geometry, false, onlyUnmeasured && replaceMessageIds.length === 0);
        return nextLayout;
    }

    /** @param {{ messages?: any[]; replaceMessageIds?: number[]; materializeOptionsByMessageId?: Map<number, any> }} [options] */
    function commitStructure({
        messages = getMessages(),
        replaceMessageIds = [],
        materializeOptionsByMessageId = new Map(),
    } = {}, suspended = false) {
        assertOperational();
        if (!Array.isArray(messages)) {
            throw new TypeError('Bounded ChatSurface messages must be an array');
        }
        /** @type {any} */
        let geometry;
        /** @type {any} */
        let nextLayout;
        controller.reconcilePlanned({
            messages,
            replaceMessageIds,
            materializeOptionsByMessageId,
            plan(structure) {
                virtual.setStructure(structure.keys);
                geometry = virtual.geometry();
                nextLayout = layoutFromGeometry(geometry);
                return { indices: nextLayout.projection.indices.slice() };
            },
        });
        finishProjection(nextLayout, geometry, suspended, replaceMessageIds.length === 0);
        return nextLayout;
    }

    function commitMeasurementRefresh() {
        const anchor = captureMeasurementAnchor(virtual.geometry(), tailFollow.canAutoScroll());
        virtual.invalidateMeasurements();
        if (!anchor) {
            commitCurrentGeometry();
            pendingGeometry = null;
            return;
        }
        const restore = () => (anchor.atEnd ? virtual.scrollToEnd() : virtual.scrollToAnchor(anchor.messageId, anchor.offset));
        const inPlace = virtual.measure(domAdapter.directMessages());
        if (inPlace.projectedItems.some(item => item.index === anchor.messageId)) {
            restore();
            const before = layout;
            const next = commitCurrentGeometry({ skipUnchanged: true, onlyUnmeasured: true });
            if (!hasSameDomLayout(before, next)) restore();
        } else {
            virtual.force(anchor.messageId);
            commitCurrentGeometry();
            restore();
            virtual.setMode('normal');
            commitCurrentGeometry({ skipUnchanged: true, onlyUnmeasured: true });
            restore();
        }
        tailFollow.finishMeasurementRefresh(anchor.atEnd);
        pendingGeometry = null;
    }

    function scheduleGeometryCommit() {
        if (scheduledCommit !== null || state === 'faulted' || state === 'disposed') {
            return;
        }
        scheduledCommit = requestAnimationFrame(() => {
            scheduledCommit = null;
            const change = pendingGeometry;
            pendingGeometry = null;
            if (!change || state === 'faulted' || state === 'disposed') {
                return;
            }
            try {
                if (change.scrolling && (state === 'gesture-scrolling' || !change.programmatic)) {
                    applyRuntimeDemand(true);
                    return;
                }
                if (projectionHeld) {
                    projectionDeferred = true;
                    applyRuntimeDemand(true);
                    return;
                }
                committing = true;
                if (measurementRefreshPending) {
                    measurementRefreshPending = false;
                    commitMeasurementRefresh();
                } else {
                    commitCurrentGeometry({ skipUnchanged: true, onlyUnmeasured: true });
                    if (tailFollow.canAutoScroll()) virtual.scrollToEnd();
                }
                state = 'settled';
            } catch (error) {
                fail(error);
            } finally {
                committing = false;
            }
            if (pendingGeometry) scheduleGeometryCommit();
        });
    }

    /** @param {{ messages?: any[]; materializeOptionsByMessageId?: Map<number, any> }} [options] */
    function open({ messages = getMessages(), materializeOptionsByMessageId = new Map() } = {}) {
        assertOperational();
        if (state !== 'inactive') {
            throw new Error(`Bounded ChatSurface cannot open from state ${state}`);
        }
        if (controller.getMountedMessageIds().length !== 0) {
            throw new Error('Bounded ChatSurface must open on an empty controller epoch');
        }

        try {
            state = 'bootstrapping';
            domAdapter.enableBoundedLayout();
            domAdapter.root.setAttribute('data-tt-chat-bootstrap', 'true');
            virtual.mount();
            virtual.setMode('tail');
            committing = true;
            commitStructure({ messages, materializeOptionsByMessageId });
            virtual.scrollToEnd();
            tailFollow.setFollowing(true);
            virtual.setMode('normal');
            commitCurrentGeometry({ materializeOptionsByMessageId, onlyUnmeasured: true, skipMetricsRefresh: true });
            if (tailFollow.canAutoScroll()) virtual.scrollToEnd();
            commitCurrentGeometry({ materializeOptionsByMessageId, skipUnchanged: true, onlyUnmeasured: true, skipMetricsRefresh: true });
            pendingGeometry = null;
            domAdapter.root.removeAttribute('data-tt-chat-bootstrap');
            state = 'settled';
            stopObservingTheme = observeThemeLayout(domAdapter.root,
                () => state === 'settled' && !projectionHeld && tailFollow.canAutoScroll(),
                virtual.scrollToEnd,
                () => { if (!pendingGeometry) requestLayoutCommit(); },
            );
            return snapshot();
        } catch (error) {
            throw fail(error);
        } finally {
            committing = false;
        }
    }

    /** @param {{ messages?: any[]; replaceMessageIds?: number[]; materializeOptionsByMessageId?: Map<number, any> }} [options] */
    function reconcile(options = {}) {
        assertOperational();
        if (state === 'inactive') {
            return open(options);
        }
        const wasGestureScrolling = state === 'gesture-scrolling';
        const pendingBeforeStructure = pendingGeometry;
        try {
            committing = true;
            virtual.setMode('normal');
            commitStructure(options, wasGestureScrolling);
            if (tailFollow.canAutoScroll() && !wasGestureScrolling) virtual.scrollToEnd();
            if (wasGestureScrolling) {
                pendingGeometry = pendingBeforeStructure;
            }
            state = wasGestureScrolling ? 'gesture-scrolling' : 'settled';
            return snapshot();
        } catch (error) {
            throw fail(error);
        } finally {
            committing = false;
            if (pendingGeometry) scheduleGeometryCommit();
        }
    }

    /** @param {number} messageId @param {{ replace?: boolean; materializeOptionsByMessageId?: Map<number, any> }} [options] */
    function jumpToMessage(messageId, { replace = false, materializeOptionsByMessageId = new Map() } = {}) {
        assertOperational();
        if (state === 'inactive') {
            open();
        }
        if (projectionHeld && controller.getMessageElement(messageId) === null) {
            throw new Error('Bounded ChatSurface cannot leave an active message editor');
        }
        try {
            state = 'jumping';
            committing = true;
            virtual.force(messageId);
            commitCurrentGeometry({
                replaceMessageIds: replace ? [messageId] : [],
                materializeOptionsByMessageId,
            });
            virtual.scrollToIndex(messageId, 'center');
            virtual.setMode('normal');
            commitCurrentGeometry();
            const element = controller.getMessageElement(messageId);
            if (!(element instanceof HTMLElement) || !element.isConnected) {
                throw new Error(`Bounded ChatSurface jump did not mount message ${messageId}`);
            }
            const rootRect = domAdapter.root.getBoundingClientRect();
            const targetRect = element.getBoundingClientRect();
            if (
                rootRect.height > 0
                && (targetRect.bottom <= rootRect.top || targetRect.top >= rootRect.bottom)
            ) {
                throw new Error(`Bounded ChatSurface jump target ${messageId} is outside the viewport`);
            }
            pendingGeometry = null;
            tailFollow.setFollowing(virtual.isAtEnd());
            state = 'settled';
            return element;
        } catch (error) {
            throw fail(error);
        } finally {
            committing = false;
        }
    }

    /** @param {{ includeAuxiliary?: boolean }} [options] */
    function resetEpoch({ includeAuxiliary = false } = {}) {
        if (state === 'disposed') {
            throw new Error('Bounded ChatSurface is disposed');
        }
        committing = true;
        try {
            stopGeometryTracking();
            virtual.dispose();
            controller.resetEpoch({ includeAuxiliary });
            domAdapter.disableBoundedLayout();
            virtual.reset();
            pendingGeometry = null;
            layout = null;
            runtimeDemand = [];
            projectionHeld = false;
            projectionDeferred = false;
            measurementRefreshPending = false;
            tailFollow.reset();
            state = 'inactive';
        } finally {
            committing = false;
        }
    }

    function requestLayoutCommit() {
        pendingGeometry = Object.freeze({ scrolling: false, programmatic: false });
        scheduleGeometryCommit();
    }

    function refreshLayoutMetrics() {
        assertOperational();
        measurementRefreshPending = true;
        if (projectionHeld) projectionDeferred = true;
        else if (state !== 'gesture-scrolling') requestLayoutCommit();
        return layout;
    }

    /** @param {boolean} held */
    function setProjectionHeld(held) {
        assertOperational();
        const next = Boolean(held);
        if (projectionHeld === next) {
            return;
        }
        projectionHeld = next;
        if (!projectionHeld && projectionDeferred) {
            projectionDeferred = false;
            requestLayoutCommit();
            return;
        }
        reconcileRuntimeDemand();
    }

    /**
     * Holds managed runtime admission across startup and chat-open lifecycles
     * until `APP_READY` / `CHAT_CHANGED` / `CHAT_LOADED` have settled.
     * Kept orthogonal to `resetEpoch()` so nested redirects preserve the hold.
     * @param {boolean} suspended
     */
    function setRuntimeAdmissionSuspended(suspended) {
        const next = Boolean(suspended);
        if (runtimeSuspended === next) {
            return;
        }
        runtimeSuspended = next;
        reconcileRuntimeDemand();
    }

    function snapshot() {
        return Object.freeze({
            state,
            layout,
            geometry: state === 'inactive' || state === 'disposed' ? null : virtual.geometry(),
            runtimeDemand: Object.freeze(runtimeDemand.slice()),
            runtimeSuspended,
            followingTail: tailFollow.isFollowing(),
            projectionHeld,
            projectionDeferred,
            fault: controller.getFault(),
        });
    }

    function dispose() {
        if (state === 'disposed') return;
        runtimeSuspended = false;
        if (state !== 'inactive') resetEpoch();
        tailFollow.dispose();
        virtual.dispose();
        unsubscribeFault();
        state = 'disposed';
    }

    return Object.freeze({
        open,
        reconcile,
        materializationCandidates,
        jumpToMessage,
        resetEpoch,
        refreshLayoutMetrics,
        resumeTailFollow: () => { if (state !== 'inactive' && state !== 'disposed' && state !== 'faulted') tailFollow.setFollowing(true); },
        setProjectionHeld,
        setRuntimeAdmissionSuspended,
        snapshot,
        dispose,
    });
}
