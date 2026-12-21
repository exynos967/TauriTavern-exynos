/**
 * Work around jQuery 3.5.1 Sizzle delegation overhead in modern WebViews.
 *
 * `jQuery.event.handlers` passes a single-element seed `[cur]` to `jQuery.find`,
 * which bypasses native `Element.prototype.matches` and runs `Sizzle.compile`
 * against a 50-entry FIFO cache (`cacheLength`). Once a document registers more
 * than ~50 delegated listeners (TauriTavern core alone registers ~100 `click`
 * selectors), every click re-compiles every selector on every ancestor element.
 *
 * Raising `cacheLength` avoids thrashing in direct Sizzle calls, and gating
 * delegated matching with a per-handler-list combined native `matches()` selector
 * (falling back to Sizzle for `needsContext` or non-standard selectors) skips
 * unmatched ancestors in a single native C++ check while keeping exact order.
 */

const MIN_SIZZLE_CACHE_LENGTH = 2048;
const MAX_UNSUPPORTED_SELECTORS = 2048;
const patchedJQueries = new WeakSet();

/** @param {unknown} value */
function isObjectLike(value) {
    return value !== null && (typeof value === 'object' || typeof value === 'function');
}

/**
 * @param {any} $
 * @param {Window} targetWindow
 */
function patchJQueryInstance($, targetWindow) {
    if (typeof $ !== 'function' || patchedJQueries.has($)) {
        return;
    }
    const eventApi = $.event;
    const nativeMatches = targetWindow.Element?.prototype?.matches;
    if (!eventApi
        || typeof eventApi.handlers !== 'function'
        || typeof eventApi.add !== 'function'
        || typeof eventApi.remove !== 'function'
        || typeof $.find !== 'function'
        || typeof nativeMatches !== 'function') {
        return;
    }

    patchedJQueries.add($);

    if ($.expr && typeof $.expr.cacheLength === 'number' && $.expr.cacheLength < MIN_SIZZLE_CACHE_LENGTH) {
        $.expr.cacheLength = MIN_SIZZLE_CACHE_LENGTH;
    }

    const probe = targetWindow.document?.createElement('div') ?? null;
    const unsupportedSelectors = new Set();
    const elemVersions = new WeakMap();
    const gateByHandlers = new WeakMap();

    const originalAdd = eventApi.add;
    const originalRemove = eventApi.remove;

    /** @param {unknown} elem */
    function bumpVersion(elem) {
        if (isObjectLike(elem)) {
            elemVersions.set(elem, (elemVersions.get(elem) || 0) + 1);
        }
    }

    eventApi.add = function patchedEventAdd(elem, types, handler, data, selector) {
        if (selector || (handler && typeof handler === 'object' && handler.selector)) {
            bumpVersion(elem);
        }
        return originalAdd.apply(this, arguments);
    };

    eventApi.remove = function patchedEventRemove(elem) {
        if (isObjectLike(elem) && elemVersions.has(elem)) {
            bumpVersion(elem);
        }
        return originalRemove.apply(this, arguments);
    };

    /**
     * @param {string} selector
     * @returns {boolean}
     */
    function isNativeSelectorSupported(selector) {
        if (unsupportedSelectors.has(selector) || !probe) {
            return false;
        }
        try {
            nativeMatches.call(probe, selector);
            return true;
        } catch {
            if (unsupportedSelectors.size < MAX_UNSUPPORTED_SELECTORS) {
                unsupportedSelectors.add(selector);
            }
            return false;
        }
    }

    /**
     * @param {Array<any>} handlers
     * @param {number} count
     * @param {number} version
     */
    function getDelegationGate(handlers, count, version) {
        const cached = gateByHandlers.get(handlers);
        if (cached && cached.version === version && cached.count === count) {
            return cached;
        }

        const seenNative = new Set();
        const nativeSelectors = [];
        const fallbackIndices = [];

        for (let i = 0; i < count; i += 1) {
            const handleObj = handlers[i];
            const selector = handleObj.selector;
            if (handleObj.needsContext || !isNativeSelectorSupported(selector)) {
                fallbackIndices.push(i);
                continue;
            }
            if (!seenNative.has(selector)) {
                seenNative.add(selector);
                nativeSelectors.push(selector);
            }
        }

        let combined = nativeSelectors.length > 0 ? nativeSelectors.join(',') : null;
        if (combined !== null && probe && nativeSelectors.length > 1) {
            try {
                nativeMatches.call(probe, combined);
            } catch {
                combined = null;
            }
        }

        const entry = { version, count, combined, fallbackIndices };
        gateByHandlers.set(handlers, entry);
        return entry;
    }

    /**
     * @param {Element} cur
     * @param {string} combined
     * @returns {boolean}
     */
    function matchesCombinedGate(cur, combined) {
        try {
            return nativeMatches.call(cur, combined);
        } catch {
            // Fall back to per-handler matching rather than dropping an event.
            return true;
        }
    }

    /**
     * @param {Element} cur
     * @param {any} handleObj
     * @param {any} context
     * @param {Record<string, boolean>} matchedSelectors
     * @returns {boolean}
     */
    function matchesHandler(cur, handleObj, context, matchedSelectors) {
        const selector = handleObj.selector;
        const cached = matchedSelectors[selector];
        if (cached !== undefined) {
            return cached;
        }

        let matched;
        if (handleObj.needsContext) {
            matched = $(`${selector} `, context).index(cur) > -1;
        } else if (unsupportedSelectors.has(selector)) {
            matched = $.find(`${selector} `, context, null, [cur]).length > 0;
        } else {
            try {
                matched = nativeMatches.call(cur, selector);
            } catch {
                if (unsupportedSelectors.size < MAX_UNSUPPORTED_SELECTORS) {
                    unsupportedSelectors.add(selector);
                }
                matched = $.find(`${selector} `, context, null, [cur]).length > 0;
            }
        }

        matchedSelectors[selector] = matched;
        return matched;
    }

    eventApi.handlers = function patchedEventHandlers(event, handlers) {
        const handlerQueue = [];
        const delegateCount = handlers.delegateCount;
        let cur = event.target;

        if (delegateCount && cur && cur.nodeType && !(event.type === 'click' && event.button >= 1)) {
            const version = isObjectLike(this) ? (elemVersions.get(this) || 0) : 0;
            const gate = delegateCount >= 2 ? getDelegationGate(handlers, delegateCount, version) : null;

            for (; cur !== this; cur = cur.parentNode || this) {
                if (cur.nodeType !== 1 || (event.type === 'click' && cur.disabled === true)) {
                    continue;
                }

                const matchedHandlers = [];
                if (gate && gate.combined !== null && !matchesCombinedGate(cur, gate.combined)) {
                    const fallbackIndices = gate.fallbackIndices;
                    if (fallbackIndices.length > 0) {
                        const matchedSelectors = Object.create(null);
                        for (let k = 0; k < fallbackIndices.length; k += 1) {
                            const handleObj = handlers[fallbackIndices[k]];
                            if (matchesHandler(cur, handleObj, this, matchedSelectors)) {
                                matchedHandlers.push(handleObj);
                            }
                        }
                    }
                } else {
                    const matchedSelectors = Object.create(null);
                    for (let i = 0; i < delegateCount; i += 1) {
                        const handleObj = handlers[i];
                        if (matchesHandler(cur, handleObj, this, matchedSelectors)) {
                            matchedHandlers.push(handleObj);
                        }
                    }
                }

                if (matchedHandlers.length > 0) {
                    handlerQueue.push({ elem: cur, handlers: matchedHandlers });
                }
            }
        }

        if (delegateCount < handlers.length) {
            handlerQueue.push({ elem: this, handlers: handlers.slice(delegateCount) });
        }

        return handlerQueue;
    };
}

/**
 * Installs delegated event matching and Sizzle cache tuning on `targetWindow`'s jQuery.
 * Safe to call repeatedly across the main window and same-origin iframes.
 *
 * @param {Window} [targetWindow]
 */
export function installJQueryDelegationPerf(targetWindow = window) {
    if (!targetWindow) {
        return;
    }
    patchJQueryInstance(targetWindow.jQuery, targetWindow);
    if (targetWindow.$ && targetWindow.$ !== targetWindow.jQuery) {
        patchJQueryInstance(targetWindow.$, targetWindow);
    }
}
