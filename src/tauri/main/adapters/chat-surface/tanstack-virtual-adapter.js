// @ts-check

import {
    CHAT_VIRTUAL_ESTIMATE_PX,
    CHAT_VIRTUAL_MAX_VIEWPORT_ITEMS,
    CHAT_VIRTUAL_OVERSCAN,
    CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX,
    CHAT_VIRTUAL_SCROLL_RESET_DELAY_MS,
} from '../../kernel/chat-surface/virtualization-config.js';
import {
    cappedViewportRange,
    clearNonSmoothScrollState,
    hasInlineBlockMargin,
    readLayoutMetrics,
    readMessageMargin,
    requirePixelValue,
    windowAround,
} from './tanstack-virtual-metrics.js';

/**
 * The only module allowed to touch TanStack's framework-adapter lifecycle.
 * ChatSurface consumes immutable geometry snapshots only.
 *
 * @param {{
 *   root: HTMLElement;
 *   onGeometryChange: (change: { scrolling: boolean; programmatic: boolean }) => void;
 *   onScrollOffsetChange?: (change: {
 *     offset: number;
 *     previousOffset: number | null;
 *     scrolling: boolean;
 *     programmatic: boolean;
 *     atEnd: boolean;
 *     domDistanceFromEnd: number;
 *   }) => void;
 *   virtualCore: {
 *     Virtualizer: typeof import('@tanstack/virtual-core').Virtualizer;
 *     defaultRangeExtractor: typeof import('@tanstack/virtual-core').defaultRangeExtractor;
 *     observeElementOffset: typeof import('@tanstack/virtual-core').observeElementOffset;
 *     observeElementRect: typeof import('@tanstack/virtual-core').observeElementRect;
 *   };
 *   scrollToFn: import('@tanstack/virtual-core').VirtualizerOptions<HTMLElement, HTMLElement>['scrollToFn'];
 *   readProgrammaticScroll?: () => Readonly<{ top: number | null; seq: number }>;
 *   maxViewportItems?: number;
 * }} deps
 */
export function createTanStackVirtualAdapter({
    root,
    onGeometryChange,
    onScrollOffsetChange,
    virtualCore,
    scrollToFn,
    readProgrammaticScroll,
    maxViewportItems = CHAT_VIRTUAL_MAX_VIEWPORT_ITEMS,
}) {
    if (!(root instanceof HTMLElement)) throw new TypeError('Chat virtualizer requires an HTMLElement scroll root');
    if (typeof onGeometryChange !== 'function') throw new TypeError('Chat virtualizer requires an onGeometryChange callback');
    if (!virtualCore || typeof virtualCore.Virtualizer !== 'function'
        || typeof virtualCore.defaultRangeExtractor !== 'function'
        || typeof virtualCore.observeElementOffset !== 'function'
        || typeof virtualCore.observeElementRect !== 'function') {
        throw new TypeError('Chat virtualizer requires the pinned virtual-core bundle');
    }
    if (typeof scrollToFn !== 'function') throw new TypeError('Chat virtualizer requires the ChatSurface scroll port');
    if (!Number.isInteger(maxViewportItems) || maxViewportItems < 1) {
        throw new TypeError('Chat virtualizer maxViewportItems must be a positive integer');
    }
    const { Virtualizer, defaultRangeExtractor, observeElementOffset, observeElementRect } = virtualCore;

    /** @type {readonly string[]} */
    let keys = Object.freeze([]);
    /** @type {Readonly<{ paddingStart: number; paddingEnd: number; gap: number }>} */
    let metrics = Object.freeze({ paddingStart: 0, paddingEnd: 0, gap: 0 });
    /** @type {'tail' | 'normal' | 'forced'} */
    let mode = 'tail';
    /** @type {number | null} */
    let forcedIndex = null;
    /** @type {Readonly<{ startIndex: number; endIndex: number; overscan: number; count: number }> | null} */
    let latestRange = null;
    let mounted = false;
    /** @type {number | null} */
    let pendingProgrammaticOffset = null;
    /** @type {(() => void) | null} */
    let unmount = null;
    /** @type {number | null} */
    let cachedMesMargin = null;
    /** @type {Map<HTMLElement, number> | null} */
    let batchedHeights = null;
    /** @type {WeakSet<HTMLElement>} */
    let measuredElements = new WeakSet();
    let lastObservedWidth = -1;
    let lastObservedHeight = 0;
    let metricsInitialized = false;
    let tailFollowEnabled = true;
    /** @type {number | null} */
    let lastObservedOffset = null;
    let lastSeenProgrammaticSeq = 0;

    /** @param {number} offset */
    function matchesProgrammaticWrite(offset) {
        if (pendingProgrammaticOffset !== null && Math.abs(offset - pendingProgrammaticOffset) < 1.5) {
            return true;
        }
        const prog = readProgrammaticScroll?.() ?? null;
        return prog !== null && prog.seq !== lastSeenProgrammaticSeq && prog.top !== null && Math.abs(offset - prog.top) < 1.5;
    }

    /** @type {typeof observeElementRect} */
    const trackingObserveElementRect = (instance, cb) => observeElementRect(instance, (rect) => {
        if (lastObservedWidth !== -1 && rect.width !== lastObservedWidth) measuredElements = new WeakSet();
        lastObservedWidth = rect.width;
        lastObservedHeight = rect.height;
        cb(rect);
    });
    /** @type {typeof observeElementOffset} */
    const trackingObserveElementOffset = (instance, cb) => observeElementOffset(instance, (offset, isScrolling) => {
        const pendingBefore = pendingProgrammaticOffset;
        const prog = readProgrammaticScroll?.() ?? null;
        const matchedVirtual = pendingBefore !== null && Math.abs(offset - pendingBefore) < 1.5;
        const matchedAdapter = prog !== null && prog.seq !== lastSeenProgrammaticSeq && prog.top !== null && Math.abs(offset - prog.top) < 1.5;
        const matchedProgrammatic = matchedVirtual || matchedAdapter;
        if (pendingBefore !== null && !matchedVirtual) pendingProgrammaticOffset = null;
        const previousOffset = lastObservedOffset;
        lastObservedOffset = offset;
        cb(offset, isScrolling);
        if (pendingBefore !== null && pendingProgrammaticOffset === pendingBefore) pendingProgrammaticOffset = null;
        if (prog !== null) lastSeenProgrammaticSeq = prog.seq;
        const domDistanceFromEnd = Math.max(0, (root.scrollHeight - root.clientHeight) - offset);
        onScrollOffsetChange?.(Object.freeze({
            offset,
            previousOffset,
            scrolling: isScrolling,
            programmatic: matchedProgrammatic || /** @type {any} */ (instance).scrollState?.behavior === 'smooth',
            atEnd: computeAtEndFromVirtualState(),
            domDistanceFromEnd,
        }));
    });

    function computeAtEndFromVirtualState() {
        const viewportHeight = lastObservedHeight > 0 ? lastObservedHeight : (virtualizer.scrollRect?.height ?? 0);
        if (mode === 'tail' || viewportHeight <= 0) {
            return virtualizer.isAtEnd(CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX);
        }
        const maxOffset = Math.max(0, virtualizer.getTotalSize() - viewportHeight);
        const scrollOffset = pendingProgrammaticOffset ?? ((virtualizer.scrollOffset ?? 0) + (virtualizer.scrollAdjustments ?? 0));
        return (maxOffset - scrollOffset) <= CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX;
    }

    /** @param {HTMLElement} element @param {ResizeObserverEntry | undefined} entry */
    function measureMessage(element, entry) {
        const borderBox = entry?.borderBoxSize?.[0];
        const blockSize = borderBox
            ? borderBox.blockSize
            : (batchedHeights?.has(element) ? batchedHeights.get(element) : element.getBoundingClientRect().height);
        const margin = hasInlineBlockMargin(element)
            ? readMessageMargin(element)
            : (cachedMesMargin ?? (cachedMesMargin = readMessageMargin(element)));
        return requirePixelValue(blockSize, 'message block size') + margin;
    }

    /** @type {import('@tanstack/virtual-core').VirtualizerOptions<HTMLElement, HTMLElement>['scrollToFn']} */
    const trackedScrollToFn = (offset, options, instance) => {
        const before = root.scrollTop;
        scrollToFn(offset, options, instance);
        const after = root.scrollTop;
        // Record the browser's actual clamped offset (skipping no-ops) and drop non-smooth
        // `scrollState` so >1.01px fractional-DPI clamping cannot trap TanStack's 5s rAF loop.
        if (after !== before) pendingProgrammaticOffset = after;
        lastObservedOffset = after;
        clearNonSmoothScrollState(instance);
    };

    /**
     * @param {{ startIndex: number; endIndex: number; overscan: number; count: number }} range
     * @param {'tail' | 'normal' | 'forced'} rangeMode
     * @param {number | null} rangeForcedIndex
     */
    function viewportIndicesForRange(range, rangeMode, rangeForcedIndex) {
        if (rangeMode === 'tail') return [];
        if (rangeMode === 'forced') {
            if (rangeForcedIndex === null) throw new Error('Chat virtualizer forced mode is missing its target');
            return windowAround(range.count, rangeForcedIndex, maxViewportItems);
        }
        return cappedViewportRange(range, maxViewportItems, defaultRangeExtractor);
    }

    /**
     * @param {readonly string[]} optionKeys
     * @returns {import('@tanstack/virtual-core').VirtualizerOptions<HTMLElement, HTMLElement>}
     */
    function createOptions(optionKeys) {
        const capturedKeys = optionKeys;
        const capturedMode = mode;
        const capturedForcedIndex = forcedIndex;
        /** @param {{ startIndex: number; endIndex: number; overscan: number; count: number }} range */
        const rangeExtractor = range => {
            latestRange = Object.freeze({ ...range });
            const viewport = viewportIndicesForRange(range, capturedMode, capturedForcedIndex);
            if (range.count === 0) {
                return viewport;
            }
            const tail = range.count - 1;
            return viewport.includes(tail) ? viewport : [...viewport, tail];
        };
        return {
            count: capturedKeys.length,
            getScrollElement: () => root,
            estimateSize: () => CHAT_VIRTUAL_ESTIMATE_PX,
            getItemKey: /** @param {number} index */ index => {
                const key = capturedKeys[index];
                if (key === undefined) {
                    throw new Error(`Chat virtualizer cannot resolve key ${index}`);
                }
                return key;
            },
            rangeExtractor,
            overscan: CHAT_VIRTUAL_OVERSCAN,
            paddingStart: metrics.paddingStart,
            paddingEnd: metrics.paddingEnd,
            gap: metrics.gap,
            scrollMargin: 0,
            indexAttribute: 'data-tt-virtual-index',
            anchorTo: 'end',
            followOnAppend: tailFollowEnabled ? 'auto' : false,
            scrollEndThreshold: tailFollowEnabled ? CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX : -1,
            isScrollingResetDelay: CHAT_VIRTUAL_SCROLL_RESET_DELAY_MS,
            useScrollendEvent: true,
            useAnimationFrameWithResizeObserver: false,
            observeElementRect: trackingObserveElementRect,
            observeElementOffset: trackingObserveElementOffset,
            scrollToFn: trackedScrollToFn,
            measureElement: measureMessage,
            onChange(/** @type {any} */ _instance, /** @type {boolean} */ sync) {
                const matchedProgrammaticWrite = sync && matchesProgrammaticWrite(root.scrollTop);
                onGeometryChange(Object.freeze({
                    scrolling: _instance.isScrolling,
                    programmatic: matchedProgrammaticWrite || _instance.scrollState?.behavior === 'smooth',
                }));
            },
        };
    }

    const virtualizer = new Virtualizer(createOptions(keys));

    function applyOptions() {
        latestRange = null;
        virtualizer.setOptions(createOptions(keys));
    }

    function mount() {
        if (mounted) {
            throw new Error('Chat virtualizer is already mounted');
        }
        mounted = true;
        unmount = virtualizer._didMount();
        virtualizer._willUpdate();
    }

    /** @param {readonly string[]} nextKeys */
    function setStructure(nextKeys) {
        if (!Array.isArray(nextKeys) || !Object.isFrozen(nextKeys)) {
            throw new Error('Chat virtualizer requires immutable structure keys');
        }
        if (new Set(nextKeys).size !== nextKeys.length) {
            throw new Error('Chat virtualizer structure contains duplicate keys');
        }
        keys = nextKeys;
        if (!metricsInitialized) {
            metrics = readLayoutMetrics(root);
            metricsInitialized = true;
            cachedMesMargin = null;
        }
        if (forcedIndex !== null && forcedIndex >= keys.length) {
            forcedIndex = null;
            mode = 'tail';
        }
        applyOptions();
    }

    function refreshMetrics() {
        const next = readLayoutMetrics(root);
        metricsInitialized = true;
        if (
            next.paddingStart !== metrics.paddingStart
            || next.paddingEnd !== metrics.paddingEnd
            || next.gap !== metrics.gap
        ) {
            metrics = next;
            cachedMesMargin = null;
            applyOptions();
        }
        return metrics;
    }

    function invalidateMeasurements() {
        refreshMetrics();
        cachedMesMargin = null;
        measuredElements = new WeakSet();
        virtualizer.measure();
        return metrics;
    }

    /** @param {'tail' | 'normal'} nextMode */
    function setMode(nextMode) {
        if (nextMode !== 'tail' && nextMode !== 'normal') {
            throw new Error(`Unsupported chat virtualizer mode: ${String(nextMode)}`);
        }
        mode = nextMode;
        forcedIndex = null;
        applyOptions();
    }

    /** @param {number} messageId */
    function force(messageId) {
        if (!Number.isInteger(messageId) || messageId < 0 || messageId >= keys.length) {
            throw new RangeError(`Chat virtualizer target ${messageId} is outside the structure`);
        }
        mode = 'forced';
        forcedIndex = messageId;
        applyOptions();
    }

    function geometry() {
        const virtualItems = virtualizer.getVirtualItems();
        const range = latestRange;
        const viewportIndices = range
            ? viewportIndicesForRange(range, mode, forcedIndex)
            : [];
        const projectedIndices = keys.length === 0
            ? []
            : viewportIndices.includes(keys.length - 1)
                ? viewportIndices
                : [...viewportIndices, keys.length - 1];
        const itemsByIndex = new Map(virtualItems.map(item => [item.index, item]));
        /** @param {number[]} indices */
        const requireItems = indices => indices.map(index => {
            const item = itemsByIndex.get(index);
            if (!item) {
                throw new Error(`Chat virtualizer is missing measurement ${index}`);
            }
            return Object.freeze({
                index: item.index,
                key: item.key,
                start: item.start,
                end: item.end,
                size: item.size,
            });
        });
        const visibleMessageIds = range
            ? viewportIndices.filter(index => index >= range.startIndex && index <= range.endIndex)
            : [];
        return Object.freeze({
            count: keys.length,
            mode,
            metrics,
            viewportItems: Object.freeze(requireItems(viewportIndices)),
            projectedItems: Object.freeze(requireItems(projectedIndices)),
            visibleMessageIds: Object.freeze(visibleMessageIds),
            totalSize: virtualizer.getTotalSize(),
            isScrolling: virtualizer.isScrolling,
            atEnd: computeAtEndFromVirtualState(),
            scrollOffset: virtualizer.scrollOffset ?? 0,
        });
    }

    /** @param {Iterable<HTMLElement>} elements @param {{ onlyUnmeasured?: boolean }} [options] */
    function measure(elements, { onlyUnmeasured = false } = {}) {
        /** @type {HTMLElement[]} */
        const list = [];
        for (const element of elements) {
            if (!(element instanceof HTMLElement) || !element.classList.contains('mes')) {
                throw new TypeError('Chat virtualizer can only measure message elements');
            }
            if (!onlyUnmeasured || !measuredElements.has(element)) {
                list.push(element);
            }
        }
        if (list.length === 0) {
            virtualizer.measureElement(null);
            virtualizer._willUpdate();
            return geometry();
        }
        // Pure read pass before virtualizer.measureElement writes scroll adjustments,
        // preventing N-way read/write forced synchronous layout thrashing per frame.
        const heights = new Map();
        for (const element of list) {
            heights.set(element, element.getBoundingClientRect().height);
            if (cachedMesMargin === null && !hasInlineBlockMargin(element)) {
                cachedMesMargin = readMessageMargin(element);
            }
        }
        batchedHeights = heights;
        try {
            for (const element of list) {
                virtualizer.measureElement(element);
                measuredElements.add(element);
            }
            virtualizer.measureElement(null);
            virtualizer._willUpdate();
        } finally {
            batchedHeights = null;
        }
        return geometry();
    }

    /** @param {boolean} enabled */
    function setTailFollowEnabled(enabled) {
        const next = Boolean(enabled);
        if (tailFollowEnabled === next) return;
        tailFollowEnabled = next;
        virtualizer.options.followOnAppend = tailFollowEnabled ? 'auto' : false;
        virtualizer.options.scrollEndThreshold = tailFollowEnabled ? CHAT_VIRTUAL_SCROLL_END_THRESHOLD_PX : -1;
    }

    function scrollToEnd() {
        const maxTop = Math.max(0, root.scrollHeight - root.clientHeight);
        if (Math.abs(root.scrollTop - maxTop) > 0.5) {
            trackedScrollToFn(maxTop, { behavior: 'auto' }, virtualizer);
        } else {
            lastObservedOffset = root.scrollTop;
            clearNonSmoothScrollState(virtualizer);
        }
        virtualizer.scrollOffset = root.scrollTop;
    }

    /** @param {number} messageId @param {'start' | 'center' | 'end'} [align] */
    function scrollToIndex(messageId, align = 'center') {
        if (!Number.isInteger(messageId) || messageId < 0 || messageId >= keys.length) {
            throw new RangeError(`Chat virtualizer target ${messageId} is outside the structure`);
        }
        virtualizer.scrollToIndex(messageId, { align, behavior: 'auto' });
        virtualizer.scrollOffset = root.scrollTop;
    }

    /** @param {number} messageId @param {number} offset */
    function scrollToAnchor(messageId, offset) {
        if (!Number.isFinite(offset) || offset < 0) {
            throw new TypeError('Chat virtualizer anchor offset must be a non-negative finite number');
        }
        const item = virtualizer.getVirtualItems().find(candidate => candidate.index === messageId);
        if (!item) {
            throw new Error(`Chat virtualizer cannot restore unmounted anchor ${messageId}`);
        }
        const boundedOffset = Math.min(offset, Math.max(item.size - 1, 0));
        scrollToIndex(messageId, 'start');
        if (boundedOffset > 0) {
            virtualizer.scrollToOffset(root.scrollTop + boundedOffset, { behavior: 'auto' });
            virtualizer.scrollOffset = root.scrollTop;
        }
    }

    function dispose() {
        if (!mounted) return;
        mounted = false;
        unmount?.();
        unmount = null;
    }

    function reset() {
        if (mounted) throw new Error('Chat virtualizer must be unmounted before reset');
        keys = Object.freeze([]);
        mode = 'tail';
        forcedIndex = null;
        metrics = Object.freeze({ paddingStart: 0, paddingEnd: 0, gap: 0 });
        cachedMesMargin = null;
        batchedHeights = null;
        measuredElements = new WeakSet();
        lastObservedWidth = -1;
        lastObservedHeight = 0;
        metricsInitialized = false;
        latestRange = null;
        pendingProgrammaticOffset = null;
        tailFollowEnabled = true;
        lastObservedOffset = null;
        lastSeenProgrammaticSeq = readProgrammaticScroll?.().seq ?? 0;
        virtualizer.setOptions(createOptions(keys));
        virtualizer.measure();
    }

    return Object.freeze({
        mount,
        setStructure,
        refreshMetrics,
        invalidateMeasurements,
        setMode,
        setTailFollowEnabled,
        force,
        geometry,
        measure,
        scrollToEnd,
        scrollToIndex,
        scrollToAnchor,
        viewportHeight: () => (lastObservedHeight > 0 ? lastObservedHeight : root.clientHeight),
        isAtEnd: computeAtEndFromVirtualState,
        reset,
        dispose,
    });
}
