// @ts-check

import {
    Virtualizer,
    defaultRangeExtractor,
    observeElementOffset,
    observeElementRect,
} from '../../../lib.js';

const DEFAULT_ESTIMATE_PX = 40;
const DEFAULT_OVERSCAN = 3;
const MIN_LIST_WINDOW_PX = 400;

/**
 * @typedef {object} WorldInfoVirtualMountOptions
 * @property {any[]} items
 * @property {HTMLElement | DocumentFragment | null} [keywordHeaders]
 * @property {boolean} [virtualize]
 * @property {number | null} [jumpIndex]
 * @property {(nodes: Node | Node[]) => void} [appendNodes]
 * @property {(item: any, index: number) => HTMLElement | null} createRow
 * @property {(element: HTMLElement, index: number) => void} [onUnmountRow]
 * @property {(element: HTMLElement, index: number) => void} [onRowMounted]
 * @property {(element: HTMLElement) => void} [onJumpTargetMounted]
 */

/**
 * Reads an element's vertical margins once.
 * @param {HTMLElement} element
 */
function readRowVerticalMargin(element) {
    const style = getComputedStyle(element);
    const marginTop = Number.parseFloat(style.marginTop || '0') || 0;
    const marginBottom = Number.parseFloat(style.marginBottom || '0') || 0;
    return marginTop + marginBottom;
}

/**
 * Creates a `@tanstack/virtual-core` backed list host for `#world_popup_entries_list`.
 * Preserves incremental DOM identity for mounted rows and pins expanded/focused rows so
 * active editors never unmount while scrolling.
 *
 * @param {{
 *   scrollElement: HTMLElement | null;
 *   listElement: HTMLElement;
 *   estimateSize?: number;
 *   overscan?: number;
 * }} options
 */
export function createWorldInfoVirtualList({
    scrollElement,
    listElement,
    estimateSize = DEFAULT_ESTIMATE_PX,
    overscan = DEFAULT_OVERSCAN,
}) {
    const effectiveScrollEl = scrollElement ?? listElement;

    /** @type {any[]} */
    let items = [];
    /** @type {boolean} */
    let virtualize = true;
    /** @type {((item: any, index: number) => HTMLElement | null) | null} */
    let createRowFn = null;
    /** @type {((element: HTMLElement, index: number) => void) | null} */
    let onUnmountRowFn = null;
    /** @type {((element: HTMLElement, index: number) => void) | null} */
    let onRowMountedFn = null;

    /** @type {Map<number, HTMLElement>} */
    const mountedByIndex = new Map();
    /** @type {WeakMap<Element, number>} */
    const indexByElement = new WeakMap();
    /** @type {Set<number>} */
    const expandedIndices = new Set();
    /** @type {number | null} */
    let pinnedJumpIndex = null;

    /** @type {HTMLElement | null} */
    let topSpacer = null;
    /** @type {HTMLElement | null} */
    let bottomSpacer = null;
    /** @type {HTMLElement[]} */
    let gapSpacers = [];
    /** @type {HTMLElement | null} */
    let headerAnchor = null;

    /** @type {Virtualizer<HTMLElement, HTMLElement> | null} */
    let virtualizer = null;
    /** @type {(() => void) | null} */
    let unsubscribeVirtualizer = null;
    /** @type {ResizeObserver | null} */
    let marginResizeObserver = null;
    /** @type {MutationObserver | null} */
    let pendingMountObserver = null;
    let isReconciling = false;
    let pendingReconcile = false;
    /** @type {number | null} */
    let cachedRowMargin = null;
    let pendingMarginRefresh = false;
    /** @type {number | null} */
    let marginFlushRafId = null;

    function flushMarginRefresh() {
        marginFlushRafId = null;
        if (!virtualizer || !virtualize || !pendingMarginRefresh) {
            pendingMarginRefresh = false;
            return;
        }
        pendingMarginRefresh = false;
        refreshScrollMargin();
    }

    function scheduleMarginRefresh() {
        pendingMarginRefresh = true;
        if (marginFlushRafId !== null) return;
        if (typeof requestAnimationFrame === 'function') {
            marginFlushRafId = requestAnimationFrame(flushMarginRefresh);
        } else {
            flushMarginRefresh();
        }
    }

    /**
     * Measures a row's block size including vertical margins, preferring ResizeObserver borderBoxSize
     * and cached vertical margin to avoid repeated getBoundingClientRect/getComputedStyle thrashing.
     * @param {HTMLElement} element
     * @param {ResizeObserverEntry | undefined} entry
     * @param {number} fallback
     */
    function measureRowHeight(element, entry, fallback) {
        const borderBox = entry?.borderBoxSize?.[0];
        let rectHeight = borderBox && Number.isFinite(borderBox.blockSize) && borderBox.blockSize > 0
            ? borderBox.blockSize
            : element.getBoundingClientRect().height;
        if (!Number.isFinite(rectHeight) || rectHeight <= 0) {
            return fallback;
        }
        if (cachedRowMargin === null) {
            cachedRowMargin = readRowVerticalMargin(element);
        }
        return rectHeight + cachedRowMargin;
    }

    /** @param {'top' | 'bottom' | 'gap'} kind */
    function createSpacer(kind) {
        const el = document.createElement('div');
        el.className = 'tt-wi-spacer';
        el.dataset.ttWiSpacer = kind;
        el.setAttribute('aria-hidden', 'true');
        el.style.height = '0px';
        el.style.display = 'none';
        return el;
    }

    /** @param {HTMLElement | null} spacer @param {number} height */
    function setSpacerHeight(spacer, height) {
        if (!spacer) return;
        const clamped = Math.max(0, Math.round(height));
        if (clamped <= 0) {
            if (spacer.style.display !== 'none') {
                spacer.style.display = 'none';
                spacer.style.height = '0px';
            }
            return;
        }
        if (spacer.style.display === 'none') {
            spacer.style.display = 'block';
        }
        const px = `${clamped}px`;
        if (spacer.style.height !== px) {
            spacer.style.height = px;
        }
    }

    function computeScrollMargin() {
        if (effectiveScrollEl === listElement || !listElement.isConnected || !effectiveScrollEl.isConnected) {
            return 0;
        }
        const scrollRect = effectiveScrollEl.getBoundingClientRect();
        if (scrollRect.height <= 0) {
            return 0;
        }
        const listRect = listElement.getBoundingClientRect();
        const headerHeight = headerAnchor && headerAnchor.isConnected
            ? headerAnchor.getBoundingClientRect().height
            : 0;
        return Math.max(0, Math.round((listRect.top - scrollRect.top) + effectiveScrollEl.scrollTop + headerHeight));
    }

    function findFocusedRowIndex() {
        const active = document.activeElement;
        if (!(active instanceof Element) || !listElement.contains(active)) {
            return null;
        }
        const row = active.closest('.world_entry');
        if (!row) return null;
        const idx = indexByElement.get(row);
        return typeof idx === 'number' ? idx : null;
    }

    function refreshScrollMargin() {
        if (!virtualizer || !virtualize) return;
        const nextMargin = computeScrollMargin();
        if (virtualizer.options.scrollMargin !== nextMargin) {
            virtualizer.setOptions({
                ...virtualizer.options,
                scrollMargin: nextMargin,
            });
            virtualizer._willUpdate();
            reconcileVirtualRows();
        }
    }

    function reconcileVirtualRows() {
        if (!virtualizer || !virtualize || !createRowFn || !topSpacer || !bottomSpacer) {
            return;
        }
        if (isReconciling) {
            pendingReconcile = true;
            return;
        }
        isReconciling = true;
        try {
            const virtualItems = virtualizer.getVirtualItems();
            const desiredIndices = new Set(virtualItems.map(/** @param {any} v */ v => v.index));

            // 1. Unmount rows that left the virtual window (and are not pinned).
            let didUnmount = false;
            for (const [index, el] of [...mountedByIndex.entries()]) {
                if (!desiredIndices.has(index)) {
                    mountedByIndex.delete(index);
                    indexByElement.delete(el);
                    onUnmountRowFn?.(el, index);
                    if (el.parentNode === listElement) {
                        el.remove();
                    }
                    didUnmount = true;
                }
            }
            if (didUnmount) {
                virtualizer.measureElement(null);
            }

            // 2. Remove stale gap spacers before reconciling rows + any non-contiguous gaps.
            for (const gap of gapSpacers) {
                gap.remove();
            }
            gapSpacers.length = 0;

            // 3. Materialize entering rows and place them in exact ascending order between spacers.
            const newlyMounted = [];
            /** @type {ChildNode | null} */
            let cursor = topSpacer.nextSibling;
            /** @type {import('@tanstack/virtual-core').VirtualItem | null} */
            let prevItem = null;
            for (const vItem of virtualItems) {
                if (prevItem && vItem.index > prevItem.index + 1) {
                    const gapHeight = Math.round(vItem.start - prevItem.end);
                    if (gapHeight > 0) {
                        const gapEl = createSpacer('gap');
                        setSpacerHeight(gapEl, gapHeight);
                        listElement.insertBefore(gapEl, cursor ?? bottomSpacer);
                        gapSpacers.push(gapEl);
                    }
                }
                const idx = vItem.index;
                let rowEl = mountedByIndex.get(idx) ?? null;
                if (!rowEl) {
                    const item = items[idx];
                    if (item === undefined) continue;
                    rowEl = createRowFn(item, idx);
                    if (!rowEl) continue;
                    rowEl.dataset.index = String(idx);
                    mountedByIndex.set(idx, rowEl);
                    indexByElement.set(rowEl, idx);
                    newlyMounted.push({ rowEl, idx });
                }

                if (cursor !== rowEl) {
                    listElement.insertBefore(rowEl, cursor ?? bottomSpacer);
                } else {
                    cursor = cursor.nextSibling;
                }
                prevItem = vItem;
            }

            // 4. Compute top and bottom spacer heights to maintain accurate total scroll height.
            const scrollMargin = virtualizer.options.scrollMargin || 0;
            const totalSize = virtualizer.getTotalSize();
            if (virtualItems.length === 0) {
                setSpacerHeight(topSpacer, 0);
                setSpacerHeight(bottomSpacer, totalSize);
            } else {
                const first = virtualItems[0];
                const last = virtualItems[virtualItems.length - 1];
                const topHeight = Math.max(0, first.start - scrollMargin);
                const bottomHeight = Math.max(0, totalSize - (last.end - scrollMargin));
                setSpacerHeight(topSpacer, topHeight);
                setSpacerHeight(bottomSpacer, bottomHeight);
            }

            // 4. Observe & notify newly mounted rows after DOM attachment.
            for (const { rowEl, idx } of newlyMounted) {
                virtualizer.measureElement(rowEl);
                onRowMountedFn?.(rowEl, idx);
            }
        } finally {
            isReconciling = false;
            if (pendingReconcile) {
                pendingReconcile = false;
                reconcileVirtualRows();
            }
        }
    }

    function teardown() {
        unsubscribeVirtualizer?.();
        unsubscribeVirtualizer = null;
        virtualizer = null;

        if (marginFlushRafId !== null && typeof cancelAnimationFrame === 'function') {
            cancelAnimationFrame(marginFlushRafId);
        }
        marginFlushRafId = null;
        pendingMarginRefresh = false;

        marginResizeObserver?.disconnect();
        marginResizeObserver = null;
        pendingMountObserver?.disconnect();
        pendingMountObserver = null;

        for (const [index, el] of mountedByIndex.entries()) {
            onUnmountRowFn?.(el, index);
        }
        mountedByIndex.clear();
        expandedIndices.clear();
        pinnedJumpIndex = null;

        for (const gap of gapSpacers) {
            gap.remove();
        }
        gapSpacers.length = 0;
        topSpacer?.remove();
        bottomSpacer?.remove();
        topSpacer = null;
        bottomSpacer = null;
        headerAnchor = null;

        items = [];
        createRowFn = null;
        onUnmountRowFn = null;
        onRowMountedFn = null;
        cachedRowMargin = null;
    }

    /**
     * Scrolls `effectiveScrollEl` so `target` aligns inside the scroll viewport and notifies the caller.
     * @param {HTMLElement} target
     * @param {((element: HTMLElement) => void) | undefined} onJumpTargetMounted
     */
    function revealJumpTarget(target, onJumpTargetMounted) {
        if (!target.isConnected) return;
        if (effectiveScrollEl) {
            const scrollRect = effectiveScrollEl.getBoundingClientRect();
            const targetRect = target.getBoundingClientRect();
            effectiveScrollEl.scrollTop = Math.max(0, effectiveScrollEl.scrollTop + (targetRect.top - scrollRect.top));
        }
        onJumpTargetMounted?.(target);
    }

    /**
     * Flushes `onRowMounted` callbacks and jump target reveal once deferred-append rows connect.
     * @param {{ rowEl: HTMLElement, idx: number }[]} mounted
     * @param {HTMLElement | null} jumpTarget
     * @param {((element: HTMLElement) => void) | undefined} onJumpTargetMounted
     */
    function observeDeferredMount(mounted, jumpTarget, onJumpTargetMounted) {
        const pendingRows = new Set(mounted);
        let jumpPending = Boolean(jumpTarget);

        const flushConnected = () => {
            for (const entry of Array.from(pendingRows)) {
                if (!entry.rowEl.isConnected) continue;
                pendingRows.delete(entry);
                onRowMountedFn?.(entry.rowEl, entry.idx);
            }
            if (jumpPending && jumpTarget?.isConnected) {
                jumpPending = false;
                revealJumpTarget(jumpTarget, onJumpTargetMounted);
            }
            if (pendingRows.size === 0 && !jumpPending) {
                pendingMountObserver?.disconnect();
                pendingMountObserver = null;
            }
        };

        flushConnected();
        if ((pendingRows.size === 0 && !jumpPending) || typeof MutationObserver !== 'function') {
            return;
        }

        pendingMountObserver?.disconnect();
        pendingMountObserver = new MutationObserver(flushConnected);
        pendingMountObserver.observe(listElement, { childList: true, subtree: true });
    }

    /**
     * Mounts a page of items into `#world_popup_entries_list`.
     * @param {WorldInfoVirtualMountOptions} options
     * @returns {HTMLElement | null} Mounted row element for `jumpIndex`, if requested.
     */
    function mountItems({
        items: nextItems,
        keywordHeaders = null,
        virtualize: shouldVirtualize = true,
        jumpIndex = null,
        appendNodes,
        createRow,
        onUnmountRow,
        onRowMounted,
        onJumpTargetMounted,
    }) {
        teardown();

        items = Array.isArray(nextItems) ? nextItems : [];
        virtualize = Boolean(shouldVirtualize);
        createRowFn = createRow;
        onUnmountRowFn = onUnmountRow ?? null;
        onRowMountedFn = onRowMounted ?? null;

        let appendDeferred = false;
        if (keywordHeaders) {
            if (keywordHeaders instanceof HTMLElement) {
                headerAnchor = keywordHeaders;
            } else {
                const firstEl = keywordHeaders.firstElementChild;
                headerAnchor = firstEl instanceof HTMLElement ? firstEl : null;
            }
            if (appendNodes) {
                appendNodes(keywordHeaders);
                if (headerAnchor && !listElement.contains(headerAnchor)) {
                    // An external append interceptor captured the nodes instead of attaching them synchronously.
                    appendDeferred = true;
                    virtualize = false;
                }
            } else {
                listElement.appendChild(keywordHeaders);
            }
        }

        if (items.length === 0) {
            return null;
        }

        if (!virtualize) {
            const rowEls = [];
            const mounted = [];
            for (let idx = 0; idx < items.length; idx += 1) {
                const rowEl = createRowFn(items[idx], idx);
                if (!rowEl) continue;
                rowEl.dataset.index = String(idx);
                mountedByIndex.set(idx, rowEl);
                indexByElement.set(rowEl, idx);
                rowEls.push(rowEl);
                mounted.push({ rowEl, idx });
            }
            if (rowEls.length > 0) {
                if (appendDeferred && appendNodes) {
                    appendNodes(rowEls);
                } else {
                    const fragment = document.createDocumentFragment();
                    for (const rowEl of rowEls) fragment.appendChild(rowEl);
                    listElement.appendChild(fragment);
                }
            }
            const target = (typeof jumpIndex === 'number' && jumpIndex >= 0 && jumpIndex < items.length)
                ? (mountedByIndex.get(jumpIndex) ?? null)
                : null;
            if (appendDeferred) {
                observeDeferredMount(mounted, target, onJumpTargetMounted);
            } else {
                for (const { rowEl, idx } of mounted) {
                    onRowMountedFn?.(rowEl, idx);
                }
                if (target) {
                    revealJumpTarget(target, onJumpTargetMounted);
                }
            }
            return target;
        }

        topSpacer = createSpacer('top');
        bottomSpacer = createSpacer('bottom');
        listElement.appendChild(topSpacer);
        listElement.appendChild(bottomSpacer);

        if (typeof jumpIndex === 'number' && jumpIndex >= 0 && jumpIndex < items.length) {
            pinnedJumpIndex = jumpIndex;
        }

        const initialScrollRect = effectiveScrollEl.getBoundingClientRect();
        const initialScrollMargin = (effectiveScrollEl === listElement || !listElement.isConnected || initialScrollRect.height <= 0)
            ? 0
            : Math.max(0, Math.round(
                (listElement.getBoundingClientRect().top - initialScrollRect.top)
                + effectiveScrollEl.scrollTop
                + (headerAnchor && headerAnchor.isConnected ? headerAnchor.getBoundingClientRect().height : 0),
            ));

        /**
         * Custom range extractor merging visible viewport items with pinned active rows
         * (open editors, focused row, or jump target).
         * @param {import('@tanstack/virtual-core').Range} range
         */
        const rangeExtractor = (range) => {
            const base = defaultRangeExtractor(range);
            const focusedIndex = findFocusedRowIndex();
            if (
                expandedIndices.size === 0
                && focusedIndex === null
                && pinnedJumpIndex === null
            ) {
                return base;
            }
            const merged = new Set(base);
            for (const idx of expandedIndices) {
                if (idx >= 0 && idx < items.length) merged.add(idx);
            }
            if (focusedIndex !== null && focusedIndex >= 0 && focusedIndex < items.length) {
                merged.add(focusedIndex);
            }
            if (pinnedJumpIndex !== null && pinnedJumpIndex >= 0 && pinnedJumpIndex < items.length) {
                merged.add(pinnedJumpIndex);
            }
            return Array.from(merged).sort((a, b) => a - b);
        };

        virtualizer = new Virtualizer({
            count: items.length,
            getScrollElement: () => effectiveScrollEl,
            estimateSize: () => estimateSize,
            overscan,
            scrollMargin: initialScrollMargin,
            useAnimationFrameWithResizeObserver: true,
            rangeExtractor,
            observeElementRect: (/** @type {any} */ instance, /** @type {(rect: { width: number; height: number }) => void} */ cb) => {
                let firstReport = true;
                /** @param {{ width?: number; height?: number } | null | undefined} rect */
                const reportRect = (rect) => {
                    const margin = firstReport ? initialScrollMargin : computeScrollMargin();
                    firstReport = false;
                    const rawHeight = rect?.height ?? 0;
                    const effectiveHeight = Math.max(rawHeight, margin + MIN_LIST_WINDOW_PX);
                    cb({ width: rect?.width ?? 0, height: effectiveHeight });
                };
                reportRect({ width: initialScrollRect.width, height: initialScrollRect.height });
                return observeElementRect(instance, reportRect);
            },
            observeElementOffset: (/** @type {any} */ instance, /** @type {(offset: number, isScrolling: boolean) => void} */ cb) => observeElementOffset(
                instance,
                (/** @type {number} */ offset, /** @type {boolean} */ isScrolling) => {
                    if (isScrolling && pinnedJumpIndex !== null) {
                        pinnedJumpIndex = null;
                    }
                    cb(offset, isScrolling);
                },
            ),
            scrollToFn: (/** @type {number} */ offset, /** @type {any} */ _options, /** @type {any} */ instance) => {
                const el = instance.scrollElement;
                if (el) {
                    el.scrollTop = Math.max(0, offset);
                }
            },
            measureElement: (/** @type {HTMLElement} */ element, /** @type {ResizeObserverEntry | undefined} */ entry) => measureRowHeight(element, entry, estimateSize),
            onChange: () => {
                reconcileVirtualRows();
            },
        });

        unsubscribeVirtualizer = virtualizer._didMount();
        virtualizer._willUpdate();
        reconcileVirtualRows();

        if (typeof ResizeObserver === 'function') {
            marginResizeObserver = new ResizeObserver(() => {
                scheduleMarginRefresh();
            });
            marginResizeObserver.observe(effectiveScrollEl);
            if (headerAnchor) {
                marginResizeObserver.observe(headerAnchor);
            }
        }

        if (typeof jumpIndex === 'number' && jumpIndex >= 0 && jumpIndex < items.length) {
            const offsetInfo = virtualizer.getOffsetForIndex(jumpIndex, 'start');
            if (offsetInfo && effectiveScrollEl) {
                effectiveScrollEl.scrollTop = Math.max(0, offsetInfo[0]);
                virtualizer._willUpdate();
                reconcileVirtualRows();
            }
            const target = mountedByIndex.get(jumpIndex) ?? null;
            if (target?.isConnected) {
                onJumpTargetMounted?.(target);
            }
            return target;
        }

        return null;
    }

    /**
     * Marks a row index as expanded or collapsed so open editors stay mounted across scroll.
     * @param {HTMLElement} rowEl
     * @param {boolean} expanded
     */
    function setRowExpanded(rowEl, expanded) {
        const idx = indexByElement.get(rowEl);
        if (typeof idx !== 'number') return;
        if (expanded) {
            expandedIndices.add(idx);
        } else {
            expandedIndices.delete(idx);
        }
        if (virtualizer && virtualize && rowEl.isConnected) {
            virtualizer.measureElement(rowEl);
        }
    }

    /**
     * Requests a height re-measure for a mounted row.
     * @param {HTMLElement} rowEl
     */
    function measureRow(rowEl) {
        if (virtualizer && virtualize && rowEl.isConnected) {
            virtualizer.measureElement(rowEl);
        }
    }

    return Object.freeze({
        mountItems,
        setRowExpanded,
        measureRow,
        teardown,
        getMountedElements: () => Array.from(mountedByIndex.values()),
    });
}
