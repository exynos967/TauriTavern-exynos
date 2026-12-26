// @ts-check

import { CHAT_SURFACE_PROTOCOL_VERSION } from '../../../tauri/main/services/chat-surface/participant-registry.js';
import { getChatSurfaceParticipantRegistry } from '../../../tauri/main/services/chat-surface/runtime.js';

/**
 * Deduplicates identical inline `<style>` elements across connected `.mes_text` nodes
 * strictly in DOM document order without altering DOM element structure:
 * - Never relocates styles to `<head>` (which would reorder equal-specificity cascades).
 * - Never removes `<style>` elements or replaces them with comments (which would mutate
 *   `:last-child`, `:nth-child`, `:only-child`, or sibling selectors such as `.mes_text p:last-child`).
 * - Always keeps the LAST connected occurrence in DOM order enabled (`disabled = false`)
 *   and disables earlier identical occurrences in place (`disabled = true` / `sheet.disabled = true`)
 *   so removing or unmounting the last host immediately re-enables the previous host's `<style>`
 *   at its exact original DOM position.
 * - Never deduplicates styles with attributes, pre-existing author `disabled = true`, or
 *   `@import` / `@layer` rules whose order cannot be proven cascade-equivalent.
 * - Never retains detached `.mes_text` elements: ChatSurface mount/content leases and a
 *   lightweight container childList observer release unmounted/removed hosts immediately.
 */

const NON_DEDUP_AT_RULE_RE = /@(?:import|layer)\b/i;

/**
 * @typedef {{
 *   mesText: HTMLElement;
 *   node: HTMLStyleElement;
 *   parked: boolean;
 * }} StyleSlot
 */

/**
 * @typedef {{
 *   observer: MutationObserver;
 *   trackedMesTexts: Set<HTMLElement>;
 * }} ContainerWatcher
 */

/** @type {WeakMap<Node, Map<string, StyleSlot[]>>} */
const groupsByRoot = new WeakMap();
/** @type {Set<Map<string, StyleSlot[]>>} */
const activeRootMaps = new Set();
/** @type {WeakMap<HTMLElement, { root: Node; keys: Set<string>; container: Element | null }>} */
const ownerState = new WeakMap();
/** @type {WeakMap<Element, ContainerWatcher>} */
const containerWatchers = new WeakMap();
/** @type {Set<Element>} */
const activeWatchedContainers = new Set();
/** @type {WeakSet<HTMLStyleElement>} */
const parkedByDedup = new WeakSet();

/**
 * @param {HTMLStyleElement} styleEl
 * @param {boolean} disabled
 */
function setStyleDisabled(styleEl, disabled) {
    if (styleEl.disabled !== disabled) styleEl.disabled = disabled;
    if (styleEl.sheet && styleEl.sheet.disabled !== disabled) {
        styleEl.sheet.disabled = disabled;
    }
}

/**
 * @param {Node} node
 * @returns {string | null}
 */
function getDeduplicableCssText(node) {
    if (!(node instanceof HTMLStyleElement) || node.attributes.length > 0) {
        return null;
    }
    if ((node.disabled || node.sheet?.disabled) && !parkedByDedup.has(node)) {
        return null;
    }
    const cssText = node.textContent || '';
    if (!cssText || NON_DEDUP_AT_RULE_RE.test(cssText)) {
        return null;
    }
    return cssText;
}

/**
 * @param {Node} a
 * @param {Node} b
 * @returns {number}
 */
function compareDomOrder(a, b) {
    if (a === b) return 0;
    const pos = a.compareDocumentPosition(b);
    if (pos & Node.DOCUMENT_POSITION_FOLLOWING) return -1;
    if (pos & Node.DOCUMENT_POSITION_PRECEDING) return 1;
    return 0;
}

/**
 * @param {Node} root
 * @param {boolean} create
 * @returns {Map<string, StyleSlot[]> | undefined}
 */
function getRootGroups(root, create) {
    let groups = groupsByRoot.get(root);
    if (!groups && create) {
        groups = new Map();
        groupsByRoot.set(root, groups);
    }
    if (groups && create) {
        activeRootMaps.add(groups);
    }
    return groups;
}

/**
 * @param {StyleSlot} slot
 */
function restoreSlotStyle(slot) {
    if (!slot.parked && !parkedByDedup.has(slot.node)) {
        return;
    }
    parkedByDedup.delete(slot.node);
    setStyleDisabled(slot.node, false);
    slot.parked = false;
}

/**
 * @param {StyleSlot} slot
 */
function parkSlotStyle(slot) {
    parkedByDedup.add(slot.node);
    setStyleDisabled(slot.node, true);
    slot.parked = true;
}

/**
 * @param {HTMLElement} mesText
 * @returns {Element | null}
 */
function findMessageContainer(mesText) {
    const mes = mesText.closest('.mes');
    if (mes?.parentElement) {
        return mes.parentElement;
    }
    return mesText.parentElement;
}

/**
 * @param {Element} container
 * @param {HTMLElement} mesText
 */
function watchContainerForMesText(container, mesText) {
    let watcher = containerWatchers.get(container);
    if (!watcher) {
        /** @type {Set<HTMLElement>} */
        const trackedMesTexts = new Set();
        const observer = new MutationObserver((records) => {
            // Extensions may replace hundreds of children in one mutation batch.
            // Check each owner once instead of scanning all owners per removed node.
            /** @type {Set<Node>} */
            const removedRoots = new Set();
            for (const record of records) {
                for (const removed of record.removedNodes) {
                    if (removed instanceof HTMLElement) removedRoots.add(removed);
                }
            }
            if (!removedRoots.size) return;
            for (const candidate of trackedMesTexts) {
                if (!candidate.isConnected) {
                    releaseMessageStyles(candidate);
                    continue;
                }
                for (let node = /** @type {Node | null} */ (candidate); node && node !== container; node = node.parentNode) {
                    if (removedRoots.has(node)) {
                        releaseMessageStyles(candidate);
                        break;
                    }
                }
            }
        });
        observer.observe(container, { childList: true, subtree: true });
        watcher = { observer, trackedMesTexts };
        containerWatchers.set(container, watcher);
        activeWatchedContainers.add(container);
    }
    watcher.trackedMesTexts.add(mesText);
}

/**
 * @param {Element | null} container
 * @param {HTMLElement} mesText
 */
function unwatchContainerForMesText(container, mesText) {
    if (!container) {
        return;
    }
    const watcher = containerWatchers.get(container);
    if (!watcher) {
        return;
    }
    watcher.trackedMesTexts.delete(mesText);
    if (watcher.trackedMesTexts.size === 0) {
        watcher.observer.disconnect();
        containerWatchers.delete(container);
        activeWatchedContainers.delete(container);
    }
}

/**
 * Reconciles a single CSS text group: drops disconnected slots, sorts live slots
 * strictly in DOM document order, disables earlier duplicates in place, and ensures
 * ONLY the last connected occurrence is enabled.
 *
 * @param {Map<string, StyleSlot[]>} groups
 * @param {string} cssText
 */
function reconcileStyleGroup(groups, cssText) {
    const slots = groups.get(cssText);
    if (!slots) {
        return;
    }

    /** @type {StyleSlot[]} */
    const liveSlots = [];
    for (const slot of slots) {
        if (!slot.mesText.isConnected || !slot.mesText.contains(slot.node)) {
            restoreSlotStyle(slot);
            const state = ownerState.get(slot.mesText);
            if (state) {
                state.keys.delete(cssText);
                if (state.keys.size === 0) {
                    unwatchContainerForMesText(state.container, slot.mesText);
                    ownerState.delete(slot.mesText);
                }
            }
            continue;
        }
        liveSlots.push(slot);
    }

    if (liveSlots.length === 0) {
        groups.delete(cssText);
        if (groups.size === 0) {
            activeRootMaps.delete(groups);
        }
        return;
    }

    if (liveSlots.length > 1) {
        liveSlots.sort((a, b) => compareDomOrder(a.node, b.node));
    }

    const lastIndex = liveSlots.length - 1;
    for (let i = 0; i < lastIndex; i += 1) {
        const slot = liveSlots[i];
        if (slot) {
            parkSlotStyle(slot);
        }
    }
    const lastSlot = liveSlots[lastIndex];
    if (lastSlot) {
        restoreSlotStyle(lastSlot);
    }
    groups.set(cssText, liveSlots);
}

/**
 * Deduplicates identical inline `<style>` tags within a single message content container
 * in place (disabling earlier duplicates without removing elements from the DOM).
 *
 * @param {HTMLElement} content
 */
export function dedupeStylesWithinContent(content) {
    const styleNodes = content.querySelectorAll('style');
    if (styleNodes.length < 2) {
        return;
    }
    /** @type {Map<string, HTMLStyleElement>} */
    const lastByCss = new Map();
    for (const node of styleNodes) {
        const cssText = getDeduplicableCssText(node);
        if (!cssText) {
            continue;
        }
        const styleEl = /** @type {HTMLStyleElement} */ (node);
        const previous = lastByCss.get(cssText);
        if (previous) {
            parkedByDedup.add(previous);
            setStyleDisabled(previous, true);
        }
        lastByCss.set(cssText, styleEl);
    }
}

/**
 * Releases all deduplication state owned by `mesText`, re-enabling any parked styles
 * on `mesText` itself and promoting the new last connected host in each affected group.
 *
 * @param {HTMLElement} mesText
 */
export function releaseMessageStyles(mesText) {
    const state = ownerState.get(mesText);
    if (!state) {
        return;
    }
    ownerState.delete(mesText);
    unwatchContainerForMesText(state.container, mesText);

    const groups = groupsByRoot.get(state.root);
    if (!groups) {
        return;
    }

    for (const cssText of state.keys) {
        const slots = groups.get(cssText);
        if (!slots) {
            continue;
        }
        /** @type {StyleSlot[]} */
        const remaining = [];
        for (const slot of slots) {
            if (slot.mesText === mesText) {
                restoreSlotStyle(slot);
            } else {
                remaining.push(slot);
            }
        }
        if (remaining.length === 0) {
            groups.delete(cssText);
            if (groups.size === 0) {
                activeRootMaps.delete(groups);
            }
        } else {
            groups.set(cssText, remaining);
            reconcileStyleGroup(groups, cssText);
        }
    }
}

/**
 * Registers or refreshes a connected `.mes_text` element's deduplicable inline `<style>` tags
 * in DOM document order. Disconnected elements are released instead of retained.
 *
 * @param {HTMLElement} mesText
 */
export function syncConnectedMessageStyles(mesText) {
    if (!mesText.isConnected) {
        releaseMessageStyles(mesText);
        return;
    }

    // Unchanged parked styles remain discoverable via parkedByDedup. Toggling them
    // on and off just to rescan would unnecessarily invalidate the stylesheet.
    const previousState = ownerState.get(mesText);
    const affectedKeys = new Set();
    if (previousState) {
        const prevGroups = groupsByRoot.get(previousState.root);
        if (prevGroups) {
            for (const cssText of previousState.keys) {
                affectedKeys.add(cssText);
                const slots = prevGroups.get(cssText);
                if (!slots) continue;
                const remaining = [];
                for (const slot of slots) {
                    if (slot.mesText === mesText) {
                        if (!mesText.contains(slot.node) || getDeduplicableCssText(slot.node) !== cssText) {
                            restoreSlotStyle(slot);
                        }
                    } else {
                        remaining.push(slot);
                    }
                }
                if (remaining.length === 0) {
                    prevGroups.delete(cssText);
                } else {
                    prevGroups.set(cssText, remaining);
                }
            }
            if (prevGroups.size === 0) {
                activeRootMaps.delete(prevGroups);
            }
        }
        unwatchContainerForMesText(previousState.container, mesText);
        ownerState.delete(mesText);
    }

    const styleNodes = mesText.querySelectorAll('style');
    const root = mesText.getRootNode();
    const prevGroups = previousState ? groupsByRoot.get(previousState.root) : undefined;

    /** @type {Set<string>} */
    const nextKeys = new Set();
    /** @type {Array<{ cssText: string; node: HTMLStyleElement }>} */
    const collected = [];
    for (const node of styleNodes) {
        const cssText = getDeduplicableCssText(node);
        if (!cssText) {
            continue;
        }
        nextKeys.add(cssText);
        collected.push({ cssText, node: /** @type {HTMLStyleElement} */ (node) });
    }

    if (collected.length > 0) {
        const groups = /** @type {Map<string, StyleSlot[]>} */ (getRootGroups(root, true));
        for (const { cssText, node } of collected) {
            let slots = groups.get(cssText);
            if (!slots) {
                slots = [];
                groups.set(cssText, slots);
            }
            slots.push({ mesText, node, parked: false });
            affectedKeys.add(cssText);
        }
        const container = findMessageContainer(mesText);
        ownerState.set(mesText, { root, keys: nextKeys, container });
        if (container) {
            watchContainerForMesText(container, mesText);
        }
        for (const cssText of affectedKeys) {
            reconcileStyleGroup(groups, cssText);
        }
    }

    if (prevGroups && (!collected.length || previousState?.root !== root)) {
        for (const cssText of affectedKeys) {
            reconcileStyleGroup(prevGroups, cssText);
        }
    }
}

/**
 * Backward-compatible entrypoint called during content transaction commit.
 * Disables intra-message duplicates in place before DOM write; cross-message DOM-order
 * deduplication runs once `mesText` is connected via `syncConnectedMessageStyles`.
 *
 * @param {HTMLElement} mesText
 * @param {HTMLElement} content
 */
export function dedupeMessageStylesInContent(mesText, content) {
    releaseMessageStyles(mesText);
    dedupeStylesWithinContent(content);
}

/**
 * Releases all tracked message style state and container observers on chat epoch reset.
 */
export function resetMessageStyleRegistry() {
    for (const container of activeWatchedContainers) {
        const watcher = containerWatchers.get(container);
        watcher?.observer.disconnect();
        containerWatchers.delete(container);
    }
    activeWatchedContainers.clear();

    for (const groups of activeRootMaps) {
        for (const slots of groups.values()) {
            for (const slot of slots) {
                restoreSlotStyle(slot);
                ownerState.delete(slot.mesText);
            }
        }
        groups.clear();
    }
    activeRootMaps.clear();
}

/**
 * Creates the ChatSurface participant that synchronizes cross-message `<style>`
 * deduplication strictly with mount/content/unmount leases.
 */
export function createMessageStyleDedupParticipant() {
    return Object.freeze({
        id: 'tt-message-style-dedup',
        protocolVersion: CHAT_SURFACE_PROTOCOL_VERSION,
        /** @param {{ content: HTMLElement }} ctx */
        didMount({ content }) {
            syncConnectedMessageStyles(content);
            return () => releaseMessageStyles(content);
        },
        /** @param {{ content: HTMLElement }} ctx */
        didCommitContent({ content }) {
            syncConnectedMessageStyles(content);
            return () => releaseMessageStyles(content);
        },
    });
}

export function registerMessageStyleDedupParticipant() {
    const registry = getChatSurfaceParticipantRegistry();
    if (registry.has('tt-message-style-dedup')) {
        return null;
    }
    return registry.register(createMessageStyleDedupParticipant());
}

/**
 * Diagnostic helper for tests to verify zero retained detached message references.
 * @param {Node} [root]
 * @returns {number}
 */
export function getTrackedMessageStyleOwnerCount(root = document) {
    const groups = groupsByRoot.get(root);
    if (!groups) {
        return 0;
    }
    const owners = new Set();
    for (const slots of groups.values()) {
        for (const slot of slots) {
            owners.add(slot.mesText);
        }
    }
    return owners.size;
}
