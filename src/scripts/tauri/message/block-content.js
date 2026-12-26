// @ts-check

import { morphdom } from '../../../lib.js';
import { segmentExistingTextInElement } from '../../util/stream-fadein.js';

// Ids repeat across messages, so they do not identify nodes.
const MORPH_OPTIONS = { getNodeKey: () => undefined };
const WRITES = { childList: true, subtree: true, characterData: true, attributes: true };

/**
 * @typedef {{
 *   key: string;
 *   html: string | null;
 *   resolve: (() => { html: string | null; fragment: DocumentFragment | null }) | null;
 * }} StreamingBlockEntry
 *
 * @typedef {{
 *   headKey: string;
 *   headHtml: string;
 *   openTags: string[];
 *   children: StreamingBlockEntry[];
 * }} StreamingOpenContainerPlan
 *
 * @typedef {{
 *   blocks: StreamingBlockEntry[];
 *   openContainer: StreamingOpenContainerPlan | null;
 *   renderedParagraphs?: boolean;
 *   hookEpoch?: number;
 * }} StreamingBlockPlan
 */

/**
 * Walks down the trailing open container elements inside `headNodes` matching `openTags`.
 * Returns the deepest container element, or `null` if the DOM shape does not match `openTags`.
 * @param {ChildNode[]} headNodes
 * @param {string[]} openTags
 * @returns {HTMLElement | null}
 */
function findOpenContainerElement(headNodes, openTags) {
    /** @type {ArrayLike<ChildNode>} */
    let list = headNodes;
    /** @type {HTMLElement | null} */
    let current = null;
    for (const tagName of openTags) {
        /** @type {HTMLElement | null} */
        let lastElement = null;
        for (let i = list.length - 1; i >= 0; i--) {
            const candidate = list[i];
            if (candidate instanceof HTMLElement) {
                lastElement = candidate;
                break;
            }
        }
        if (!lastElement || lastElement.tagName.toLowerCase() !== tagName) {
            return null;
        }
        current = lastElement;
        list = current.childNodes;
    }
    return current;
}

/**
 * Materializes one block entry into detached DOM nodes, preferring a pre-sanitized DocumentFragment
 * when provided to avoid an extra innerHTML parse.
 * @param {HTMLElement} target
 * @param {HTMLElement} content
 * @param {StreamingBlockEntry} entry
 * @param {boolean} leadingNewline
 * @param {boolean} fadeIn
 * @returns {ChildNode[]}
 */
function materializeBlockEntry(target, content, entry, leadingNewline, fadeIn) {
    const resolved = entry.resolve ? entry.resolve() : { html: entry.html ?? '', fragment: null };
    const holder = /** @type {HTMLElement} */ (target.cloneNode(false));
    if (resolved.fragment) {
        if (leadingNewline) {
            holder.appendChild(document.createTextNode('\n'));
        }
        holder.appendChild(resolved.fragment);
    } else {
        holder.innerHTML = (leadingNewline ? '\n' : '') + (resolved.html ?? '');
    }
    if (fadeIn) segmentExistingTextInElement(holder);
    const parsed = [...holder.childNodes];
    content.append(...parsed);
    return parsed;
}

/**
 * Returns the first node from `groups` starting at `startIndex`, or `null`.
 * @param {ChildNode[][]} groups
 * @param {number} [startIndex=0]
 * @returns {ChildNode | null}
 */
function firstNodeFrom(groups, startIndex = 0) {
    for (let i = startIndex; i < groups.length; i++) {
        const first = groups[i]?.[0];
        if (first) return first;
    }
    return null;
}

/**
 * Slices flat `placed` nodes back into group-sized slices matching `groups`.
 * @param {ChildNode[]} placed
 * @param {ChildNode[][]} groups
 * @returns {ChildNode[][]}
 */
function slicePlacedGroups(placed, groups) {
    /** @type {ChildNode[][]} */
    const result = new Array(groups.length);
    let at = 0;
    groups.forEach((group, k) => {
        result[k] = placed.slice(at, at + group.length);
        at += group.length;
    });
    return result;
}

/**
 * Writes successive versions of an element's content, given as blocks of HTML joined by line breaks. A block equal
 * to the one in the same place of the previous write keeps its nodes; the others are morphed in place, which keeps
 * their unchanged nodes too. After anything else changes the element, the next write morphs every block.
 */
export function createBlockContent() {
    /** @type {number | undefined} */
    let hookEpoch;
    /** @type {boolean | undefined} */
    let renderedParagraphs;
    /** @type {HTMLElement | null} */
    let element = null;
    /** @type {string[]} */
    let blocks = [];
    /** @type {ChildNode[][]} */
    let nodes = [];
    /**
     * Active open-container state for the trailing unclosed wrapper (when present).
     * When `isFallback` is true, `headNodes` and `childNodes` are siblings directly inside `target`.
     * @type {{
     *   headKey: string;
     *   headNodes: ChildNode[];
     *   innerContainer: HTMLElement;
     *   isFallback: boolean;
     *   childKeys: string[];
     *   childNodes: ChildNode[][];
     * } | null}
     */
    let containerState = null;
    let foreign = true;
    // Watches the element from one write to the next; the first change by anyone else ends it.
    const observer = new MutationObserver(() => {
        foreign = true;
        observer.disconnect();
    });

    /**
     * @param {HTMLElement} target
     * @returns {boolean} Whether the element holds what the last write left, untouched since
     */
    function owns(target) {
        if (observer.takeRecords().length) {
            foreign = true;
            observer.disconnect();
        }
        return target === element && !foreign;
    }

    /**
     * @param {HTMLElement} target
     * @param {string[]} next
     * @param {{ fadeIn?: boolean }} [options]
     * @returns {{ content: HTMLElement; commit: () => HTMLElement } | null} Null when the element already holds them
     */
    function prepare(target, next, { fadeIn = false } = {}) {
        return preparePlan(target, {
            blocks: next.map(html => ({ key: html, html, resolve: null })),
            openContainer: null,
        }, { fadeIn });
    }

    /**
     * @param {HTMLElement} target
     * @param {StreamingBlockPlan} plan
     * @param {{ fadeIn?: boolean }} [options]
     * @returns {{ content: HTMLElement; commit: () => HTMLElement } | null}
     */
    function preparePlan(target, plan, { fadeIn = false } = {}) {
        // Never compare raw Markdown keys with HTML keys or a previous hook set.
        const owned = owns(target) && hookEpoch === plan.hookEpoch && renderedParagraphs === plan.renderedParagraphs;
        const nextBlocks = plan.blocks;
        const nextContainer = plan.openContainer;
        const keptBlocks = owned ? blocks : [];
        const keptContainer = owned ? containerState : null;

        const sameTop = (/** @type {number} */ i) => {
            const nextBlock = nextBlocks[i];
            return i < keptBlocks.length && nextBlock !== undefined && nextBlock.key === keptBlocks[i];
        };
        const canReuseContainer = Boolean(
            owned
            && keptContainer
            && nextContainer
            && keptContainer.headKey === nextContainer.headKey
            && keptContainer.innerContainer.isConnected
            && target.contains(keptContainer.innerContainer),
        );
        const keptChildKeys = canReuseContainer && keptContainer ? keptContainer.childKeys : [];
        const sameChild = (/** @type {number} */ i) => {
            const nextChild = nextContainer?.children[i];
            return canReuseContainer
                && nextChild !== undefined
                && i < keptChildKeys.length
                && nextChild.key === keptChildKeys[i];
        };

        const topUnchanged = owned
            && keptBlocks.length === nextBlocks.length
            && nextBlocks.every((_, i) => sameTop(i));
        const containerUnchanged = (!keptContainer && !nextContainer)
            || (canReuseContainer
                && nextContainer !== null
                && keptChildKeys.length === nextContainer.children.length
                && nextContainer.children.every((_, i) => sameChild(i)));

        if (topUnchanged && containerUnchanged) {
            return null;
        }

        // Detached container holding only the newly materialized nodes for this write.
        const content = /** @type {HTMLElement} */ (target.cloneNode(false));
        /** @param {number} i */
        const parseTop = i => materializeBlockEntry(target, content, /** @type {StreamingBlockEntry} */ (nextBlocks[i]), i > 0, fadeIn);
        /** @param {number} i */
        const parseChild = i => materializeBlockEntry(target, content, /** @type {StreamingBlockEntry} */ (nextContainer?.children[i]), true, fadeIn);
        /** @type {Array<ChildNode[] | null>} */
        const freshTop = nextBlocks.map((_, i) => sameTop(i) ? null : parseTop(i));

        /** @type {ChildNode[] | null} */
        let freshHeadNodes = null;
        /** @type {HTMLElement | null} */
        let freshInnerContainer = null;
        /** @type {Array<ChildNode[] | null>} */
        let freshChildren = [];

        if (nextContainer) {
            if (!canReuseContainer) {
                const headHolder = /** @type {HTMLElement} */ (target.cloneNode(false));
                headHolder.innerHTML = (nextBlocks.length > 0 ? '\n' : '') + nextContainer.headHtml;
                if (fadeIn) segmentExistingTextInElement(headHolder);
                freshHeadNodes = [...headHolder.childNodes];
                freshInnerContainer = findOpenContainerElement(freshHeadNodes, nextContainer.openTags);
                content.append(...freshHeadNodes);
            }
            freshChildren = nextContainer.children.map((child, i) => (
                sameChild(i) ? null : materializeBlockEntry(target, content, child, true, fadeIn)
            ));
        }

        function commit() {
            const stillOwned = owned && owns(target);
            /** @type {ChildNode[][]} */
            const nextTopNodes = new Array(nextBlocks.length);
            /** @param {ChildNode[]} from @param {number} start @param {number} stop @param {ChildNode | null} before */
            const placeTop = (from, start, stop, before) => {
                const groups = /** @type {ChildNode[][]} */ (freshTop.slice(start, stop));
                const placed = morphRun(target, from, groups.flat(), before);
                let at = 0;
                groups.forEach((group, k) => {
                    nextTopNodes[start + k] = placed.slice(at, at + group.length);
                    at += group.length;
                });
            };

            /** @type {typeof containerState} */
            let nextContainerState = null;
            /** @param {NonNullable<typeof containerState>} state */
            const containerTailNodes = state => (
                state.isFallback ? [...state.headNodes, ...state.childNodes.flat()] : state.headNodes
            );
            /** @param {NonNullable<typeof containerState>} state */
            const firstContainerNode = state => (
                state.headNodes[0] ?? (state.isFallback ? firstNodeFrom(state.childNodes) : null)
            );
            /** @param {HTMLElement} parent @param {ChildNode[]} placedHead @param {ChildNode[][]} childGroups @param {boolean} isFallback */
            const placeContainerChildren = (parent, placedHead, childGroups, isFallback) => {
                const placedChildren = morphRun(parent, [], childGroups.flat(), null);
                return {
                    headKey: /** @type {StreamingOpenContainerPlan} */ (nextContainer).headKey,
                    headNodes: placedHead,
                    innerContainer: parent,
                    isFallback,
                    childKeys: /** @type {StreamingOpenContainerPlan} */ (nextContainer).children.map(c => c.key),
                    childNodes: slicePlacedGroups(placedChildren, childGroups),
                };
            };

            if (stillOwned) {
                const tailAnchor = keptContainer ? firstContainerNode(keptContainer) : null;
                const end = Math.max(keptBlocks.length, nextBlocks.length);
                for (let i = 0; i < end;) {
                    if (sameTop(i)) {
                        nextTopNodes[i] = /** @type {ChildNode[]} */ (nodes[i]);
                        i++;
                        continue;
                    }
                    let j = i + 1;
                    while (j < end && !sameTop(j)) j++;
                    const before = j < keptBlocks.length ? (firstNodeFrom(nodes, j) ?? tailAnchor) : tailAnchor;
                    placeTop(nodes.slice(i, Math.min(j, keptBlocks.length)).flat(), i, Math.min(j, nextBlocks.length), before);
                    i = j;
                }

                if (nextContainer) {
                    if (canReuseContainer && keptContainer) {
                        const inner = keptContainer.innerContainer;
                        const prevChildNodes = keptContainer.childNodes;
                        /** @type {ChildNode[][]} */
                        const nextChildNodes = new Array(nextContainer.children.length);
                        const childEnd = Math.max(keptChildKeys.length, nextContainer.children.length);
                        for (let i = 0; i < childEnd;) {
                            if (sameChild(i)) {
                                nextChildNodes[i] = /** @type {ChildNode[]} */ (prevChildNodes[i]);
                                i++;
                                continue;
                            }
                            let j = i + 1;
                            while (j < childEnd && !sameChild(j)) j++;
                            const groups = /** @type {ChildNode[][]} */ (freshChildren.slice(i, Math.min(j, nextContainer.children.length)));
                            const before = j < keptChildKeys.length ? firstNodeFrom(prevChildNodes, j) : null;
                            const placed = morphRun(inner, prevChildNodes.slice(i, Math.min(j, keptChildKeys.length)).flat(), groups.flat(), before);
                            let at = 0;
                            groups.forEach((group, k) => {
                                nextChildNodes[i + k] = placed.slice(at, at + group.length);
                                at += group.length;
                            });
                            i = j;
                        }
                        nextContainerState = {
                            headKey: nextContainer.headKey,
                            headNodes: keptContainer.headNodes,
                            innerContainer: inner,
                            isFallback: keptContainer.isFallback,
                            childKeys: nextContainer.children.map(c => c.key),
                            childNodes: nextChildNodes,
                        };
                    } else {
                        const prevTail = keptContainer ? containerTailNodes(keptContainer) : [];
                        const headToPlace = freshHeadNodes ?? [];
                        const placedHead = morphRun(target, prevTail, headToPlace, null);
                        const inner = findOpenContainerElement(placedHead, nextContainer.openTags) ?? freshInnerContainer;
                        const childGroups = /** @type {ChildNode[][]} */ (freshChildren.map((g, i) => g ?? parseChild(i)));
                        if (inner && target.contains(inner)) {
                            nextContainerState = placeContainerChildren(inner, placedHead, childGroups, false);
                        } else {
                            // Defensive fallback if head DOM shape does not match openTags; keep flat
                            // fallback nodes tracked as owned so subsequent frames stay incremental.
                            nextContainerState = placeContainerChildren(target, placedHead, childGroups, true);
                        }
                    }
                } else if (keptContainer) {
                    for (const oldNode of containerTailNodes(keptContainer)) {
                        oldNode.remove();
                    }
                }
            } else {
                nextBlocks.forEach((_, i) => { freshTop[i] ??= parseTop(i); });
                if (nextContainer) {
                    if (!freshHeadNodes) {
                        const headHolder = /** @type {HTMLElement} */ (target.cloneNode(false));
                        headHolder.innerHTML = (nextBlocks.length > 0 ? '\n' : '') + nextContainer.headHtml;
                        if (fadeIn) segmentExistingTextInElement(headHolder);
                        freshHeadNodes = [...headHolder.childNodes];
                    }
                    const childGroups = nextContainer.children.map((child, i) => (
                        freshChildren[i] ?? materializeBlockEntry(target, content, child, true, fadeIn)
                    ));
                    const topGroups = /** @type {ChildNode[][]} */ (freshTop);
                    const allHeadAndTop = [...topGroups.flat(), ...freshHeadNodes];
                    const placedAll = morphRun(target, [...target.childNodes], allHeadAndTop, null);
                    let at = 0;
                    topGroups.forEach((group, k) => {
                        nextTopNodes[k] = placedAll.slice(at, at + group.length);
                        at += group.length;
                    });
                    const placedHead = placedAll.slice(at);
                    const inner = findOpenContainerElement(placedHead, nextContainer.openTags);
                    if (inner && target.contains(inner)) {
                        nextContainerState = placeContainerChildren(inner, placedHead, childGroups, false);
                    } else {
                        nextContainerState = placeContainerChildren(target, placedHead, childGroups, true);
                    }
                } else {
                    placeTop([...target.childNodes], 0, nextBlocks.length, null);
                }
            }

            if (element !== null && element !== target) {
                observer.disconnect();
            }
            element = target;
            hookEpoch = plan.hookEpoch;
            renderedParagraphs = plan.renderedParagraphs;
            blocks = nextBlocks.map(entry => entry.key);
            nodes = nextTopNodes;
            containerState = nextContainerState;
            foreign = false;
            observer.takeRecords();
            observer.observe(target, WRITES);
            return target;
        }

        return { content, commit };
    }

    return { owns, prepare, preparePlan };
}

/**
 * Puts `to` in place of the consecutive children `from`, which end before `before`. A node of the same name as the
 * one in its place is morphed into it, and that node stays.
 * @param {HTMLElement} parent
 * @param {ChildNode[]} from
 * @param {ChildNode[]} to
 * @param {ChildNode | null} before
 * @returns {ChildNode[]} The children now in place of `to`
 */
function morphRun(parent, from, to, before) {
    const placed = [];
    for (let k = 0; k < Math.max(from.length, to.length); k++) {
        const old = from[k];
        const node = to[k];
        if (old && node && old.nodeType === node.nodeType && old.nodeName === node.nodeName) {
            if (old.nodeType === Node.ELEMENT_NODE) {
                morphdom(old, node, MORPH_OPTIONS);
            } else if (old.nodeValue !== node.nodeValue) {
                old.nodeValue = node.nodeValue;
            }
            placed.push(old);
            continue;
        }
        if (node) {
            parent.insertBefore(node, old ?? before);
            placed.push(node);
        }
        old?.remove();
    }
    return placed;
}
