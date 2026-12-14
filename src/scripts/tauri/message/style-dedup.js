// @ts-check

/**
 * Deduplicates identical inline `<style>` elements across `.mes_text` nodes in `#chat`
 * using reference counting while preserving:
 * - exact in-place `<style>` DOM for single-owner messages;
 * - last-seen cascade order when distinct stylesheets interleave;
 * - zero leaked `<style>` tags on chat change (`resetMessageStyleRegistry`).
 */

/**
 * @typedef {{
 *   owners: Set<HTMLElement>;
 *   hostStyle: HTMLStyleElement;
 *   inHead: boolean;
 *   order: number;
 * }} StyleEntry
 */

/** @type {Map<string, StyleEntry>} */
const activeStyles = new Map();
/** @type {WeakMap<HTMLElement, Set<string>>} */
const ownerStyleKeys = new WeakMap();
let styleOrder = 0;

/**
 * @param {string} cssText
 * @param {Document} doc
 * @returns {HTMLStyleElement}
 */
function createSharedHeadStyle(cssText, doc) {
    const style = doc.createElement('style');
    style.dataset.ttMesStyleShared = '1';
    style.textContent = cssText;
    (doc.head || doc.documentElement).appendChild(style);
    return style;
}

/**
 * @param {StyleEntry} entry
 * @param {string} cssText
 * @param {Document} doc
 */
function promoteEntryToHead(entry, cssText, doc) {
    if (entry.inHead && entry.hostStyle.isConnected) {
        const container = doc.head || doc.documentElement;
        if (container.lastElementChild !== entry.hostStyle) {
            container.appendChild(entry.hostStyle);
        }
        entry.order = ++styleOrder;
        return;
    }
    if (entry.inHead) {
        entry.hostStyle.remove();
    }
    entry.hostStyle = createSharedHeadStyle(cssText, doc);
    entry.inHead = true;
    entry.order = ++styleOrder;
}

/**
 * @param {HTMLElement} mesText
 * @param {Set<string>} [keepKeys]
 */
export function releaseMessageStyles(mesText, keepKeys) {
    const previous = ownerStyleKeys.get(mesText);
    if (!previous || previous.size === 0) {
        return;
    }
    const doc = mesText.ownerDocument || document;
    for (const cssText of previous) {
        if (keepKeys?.has(cssText)) {
            continue;
        }
        const entry = activeStyles.get(cssText);
        if (!entry) {
            continue;
        }
        const hostOwnedByMesText = !entry.inHead && mesText.contains(entry.hostStyle);
        entry.owners.delete(mesText);
        if (entry.owners.size === 0) {
            if (entry.inHead) {
                entry.hostStyle.remove();
            }
            activeStyles.delete(cssText);
        } else if (hostOwnedByMesText) {
            promoteEntryToHead(entry, cssText, doc);
        }
    }
    if (!keepKeys || keepKeys.size === 0) {
        ownerStyleKeys.delete(mesText);
    }
}

/**
 * Deduplicates identical inline `<style>` tags in `content` before committing to `mesText`.
 * @param {HTMLElement} mesText
 * @param {HTMLElement} content
 */
export function dedupeMessageStylesInContent(mesText, content) {
    const styleNodes = content.querySelectorAll('style');
    if (styleNodes.length === 0) {
        releaseMessageStyles(mesText);
        return;
    }

    const doc = mesText.ownerDocument || document;
    /** @type {Set<string>} */
    const nextKeys = new Set();

    for (const node of styleNodes) {
        if (!(node instanceof HTMLStyleElement) || node.attributes.length > 0) {
            continue;
        }
        const cssText = node.textContent || '';
        if (!cssText) {
            continue;
        }

        const alreadySeenInThisMessage = nextKeys.has(cssText);
        nextKeys.add(cssText);

        if (alreadySeenInThisMessage) {
            node.remove();
            continue;
        }

        const existing = activeStyles.get(cssText);
        if (existing) {
            const hostOwnedBySelf = !existing.inHead && mesText.contains(existing.hostStyle);
            const hostDetachedOrphan = !existing.inHead && !existing.hostStyle.parentNode;
            if (hostOwnedBySelf || hostDetachedOrphan) {
                existing.hostStyle = node;
                existing.inHead = false;
                existing.owners.add(mesText);
                existing.order = ++styleOrder;
                continue;
            }
            // Another live message or shared head sheet already hosts this exact stylesheet.
            node.remove();
            existing.owners.add(mesText);
            if (existing.order < styleOrder) {
                promoteEntryToHead(existing, cssText, doc);
            }
            continue;
        }

        activeStyles.set(cssText, {
            owners: new Set([mesText]),
            hostStyle: node,
            inHead: false,
            order: ++styleOrder,
        });
    }

    releaseMessageStyles(mesText, nextKeys);
    if (nextKeys.size > 0) {
        ownerStyleKeys.set(mesText, nextKeys);
    }
}

/**
 * Releases all deduplicated shared `<style>` elements on chat epoch reset.
 */
export function resetMessageStyleRegistry() {
    for (const entry of activeStyles.values()) {
        if (entry.inHead) {
            entry.hostStyle.remove();
        }
    }
    activeStyles.clear();
    styleOrder = 0;
}
