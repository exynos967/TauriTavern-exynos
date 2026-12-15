/** @type {CSSStyleSheet} */
let dynamicStyleSheet = null;
/** @type {CSSStyleSheet} */
let dynamicExtensionStyleSheet = null;
/** @type {WeakSet<CSSStyleSheet>} */
const processedStyleSheets = new WeakSet();

const IGNORED_STYLESHEET_PATTERNS = [
    'fonts-icons.bundle.css',
    '/webfonts/',
    'fontawesome.min.css',
    'solid.min.css',
    'brands.min.css',
    'bright.min.css',
    'toastr.min.css',
    'cropper.min.css',
    'dialog-polyfill.css',
];

function shouldSkipStylesheet(sheet) {
    if (!sheet) {
        return true;
    }
    if (sheet === dynamicStyleSheet || sheet === dynamicExtensionStyleSheet || processedStyleSheets.has(sheet)) {
        return true;
    }
    const ownerId = sheet.ownerNode instanceof Element ? sheet.ownerNode.id : '';
    if (ownerId === 'dynamic-styles' || ownerId === 'dynamic-extension-styles') {
        return true;
    }
    const href = String(sheet.href || '').toLowerCase();
    if (!href) {
        return false;
    }
    return IGNORED_STYLESHEET_PATTERNS.some(pattern => href.includes(pattern));
}

function isExtensionStylesheetHref(href) {
    const normalizedHref = String(href || '').toLowerCase();
    if (!normalizedHref) {
        return false;
    }

    if (normalizedHref.includes('scripts/extensions')) {
        return true;
    }

    return normalizedHref.includes('/extensions/') && !normalizedHref.includes('/scripts/extensions/');
}

/**
 * An observer that will check if any new stylesheets are added to the head
 * @type {MutationObserver}
 */
const observer = new MutationObserver(mutations => {
    mutations.forEach(mutation => {
        if (mutation.type !== 'childList') return;

        mutation.addedNodes.forEach(node => {
            if (node instanceof HTMLLinkElement && node.tagName === 'LINK' && node.rel === 'stylesheet') {
                node.addEventListener('load', () => {
                    try {
                        applyDynamicFocusStyles(node.sheet, { fromExtension: isExtensionStylesheetHref(node.href) });
                    } catch (e) {
                        console.warn('Failed to process new stylesheet:', e);
                    }
                }, { once: true });
            }
        });
    });
});

/**
 * Splits a CSS selector list on top-level commas only, preserving commas inside
 * functional pseudo-classes (`:is(...)`, `:where(...)`, `:not(...)`, `:has(...)`) and `[...]`.
 * @param {string} selectorText
 * @returns {string[]}
 */
function splitTopLevelSelectors(selectorText) {
    if (!selectorText.includes(',')) {
        return [selectorText];
    }
    const result = [];
    let parenDepth = 0;
    let bracketDepth = 0;
    let start = 0;
    for (let i = 0; i < selectorText.length; i += 1) {
        const ch = selectorText.charCodeAt(i);
        if (ch === 40) parenDepth += 1; // (
        else if (ch === 41 && parenDepth > 0) parenDepth -= 1; // )
        else if (ch === 91) bracketDepth += 1; // [
        else if (ch === 93 && bracketDepth > 0) bracketDepth -= 1; // ]
        else if (ch === 44 && parenDepth === 0 && bracketDepth === 0) { // ,
            result.push(selectorText.slice(start, i));
            start = i + 1;
        }
    }
    result.push(selectorText.slice(start));
    return result;
}

/**
 * Generates dynamic focus styles based on the given stylesheet, taking its hover styles as reference
 *
 * @param {CSSStyleSheet} styleSheet - The stylesheet to process
 * @param {object} [options] - Optional configuration options
 * @param {boolean} [options.fromExtension=false] - Indicates if the styles are from an extension
 */
function applyDynamicFocusStyles(styleSheet, { fromExtension = false } = {}) {
    if (shouldSkipStylesheet(styleSheet)) {
        return;
    }
    processedStyleSheets.add(styleSheet);

    /** @typedef {{ type: 'media'|'supports'|'container', conditionText: string }} WrapperCond */
    /** @type {{ baseSelector: string, selector: string, rule: CSSStyleRule, wrapperSig: string, wrappers: WrapperCond[] }[]} */
    const hoverEntries = [];
    /** @type {Set<string>} */
    const focusRules = new Set();

    const PLACEHOLDER = ':__PLACEHOLDER__';

    /**
     * Builds a stable signature string for a chain of wrapper conditions so we can distinguish
     * identical selectors under different contexts (e.g., different @media queries)
     * @param {WrapperCond[]} wrappers
     * @returns {string}
     */
    function wrapperSignature(wrappers) {
        if (wrappers.length === 0) {
            return '';
        }
        return wrappers.map(w => `${w.type}:${w.conditionText}`).join(';');
    }

    /**
     * Processes the CSS rules and separates selectors for hover and focus
     * @param {CSSRuleList} rules - The CSS rules to process
     * @param {WrapperCond[]} wrappers - Current chain of wrapper conditions (@media/@supports/etc.)
     */
    function processRules(rules, wrappers = []) {
        const currentSig = wrapperSignature(wrappers);
        for (let i = 0; i < rules.length; i += 1) {
            const rule = rules[i];
            if (rule instanceof CSSStyleRule) {
                const selectorText = rule.selectorText;
                if (!selectorText) continue;
                const hasHover = selectorText.includes(':hover');
                const hasFocus = selectorText.includes(':focus');
                if (!hasHover && !hasFocus) continue;

                const selectors = splitTopLevelSelectors(selectorText);
                for (let j = 0; j < selectors.length; j += 1) {
                    const selector = selectors[j].trim();
                    if (!selector || selector.includes('::-webkit-')) continue;
                    const isHover = selector.includes(':hover');
                    const isFocus = selector.includes(':focus');
                    if (isHover && isFocus) {
                        // Rules containing both hover and focus are specific and should never be touched.
                        continue;
                    }
                    if (isHover) {
                        const baseSelector = selector.replace(/:hover/g, PLACEHOLDER).trim();
                        hoverEntries.push({ baseSelector, selector, rule, wrapperSig: currentSig, wrappers });
                    } else if (isFocus) {
                        const baseSelector = selector.replace(/:focus(-within|-visible)?/g, PLACEHOLDER).trim();
                        focusRules.add(`${baseSelector}|${currentSig}`);
                    }
                }
            } else if (rule instanceof CSSImportRule) {
                const extra = (rule.media && rule.media.mediaText) ? [{ type: 'media', conditionText: rule.media.mediaText }] : [];
                if (rule.styleSheet && rule.styleSheet.cssRules) {
                    processRules(rule.styleSheet.cssRules, [...wrappers, ...extra]);
                }
            } else if (rule instanceof CSSMediaRule) {
                processRules(rule.cssRules, [...wrappers, { type: 'media', conditionText: rule.conditionText }]);
            } else if (rule instanceof CSSSupportsRule) {
                processRules(rule.cssRules, [...wrappers, { type: 'supports', conditionText: rule.conditionText }]);
            } else if (typeof window.CSSContainerRule === 'function' && rule instanceof window.CSSContainerRule) {
                processRules(rule.cssRules, [...wrappers, { type: 'container', conditionText: rule.conditionText }]);
            }
        }
    }

    processRules(styleSheet.cssRules, []);

    if (hoverEntries.length === 0) {
        return;
    }

    // Group unmatched hover selectors by their originating CSSStyleRule so comma-separated
    // selectors are inserted once per rule instead of N duplicate times.
    /** @type {Map<CSSStyleRule, { selectors: string[], wrappers: WrapperCond[] }>} */
    const groupedByRule = new Map();
    for (const entry of hoverEntries) {
        if (focusRules.has(`${entry.baseSelector}|${entry.wrapperSig}`)) {
            continue;
        }
        let group = groupedByRule.get(entry.rule);
        if (!group) {
            group = { selectors: [], wrappers: entry.wrappers };
            groupedByRule.set(entry.rule, group);
        }
        group.selectors.push(entry.selector.replace(/:hover/g, ':focus-visible'));
    }

    if (groupedByRule.size === 0) {
        return;
    }

    const targetStyleSheet = getDynamicStyleSheet({ fromExtension });
    /** @type {string[]} */
    const cssChunks = [];
    for (const [rule, { selectors, wrappers }] of groupedByRule) {
        const focusSelector = selectors.join(', ');
        let focusRule = `${focusSelector} { ${rule.style.cssText} }`;

        if (wrappers.length > 0) {
            focusRule = wrappers.reduceRight((inner, w) => {
                if (w.type === 'media') return `@media ${w.conditionText} { ${inner} }`;
                if (w.type === 'supports') return `@supports ${w.conditionText} { ${inner} }`;
                if (w.type === 'container') return `@container ${w.conditionText} { ${inner} }`;
                return inner;
            }, focusRule);
        }
        cssChunks.push(focusRule);
    }

    if (cssChunks.length > 0) {
        const ownerNode = targetStyleSheet.ownerNode;
        if (ownerNode instanceof HTMLStyleElement) {
            // Single text-node append avoids N incremental RuleSet rebuilds from repeated insertRule().
            ownerNode.appendChild(document.createTextNode(`\n${cssChunks.join('\n')}`));
        } else {
            for (const focusRule of cssChunks) {
                try {
                    targetStyleSheet.insertRule(focusRule, targetStyleSheet.cssRules.length);
                } catch (e) {
                    console.warn('Failed to insert focus rule:', e);
                }
            }
        }
    }
}

/**
 * Retrieves the stylesheet that should be used for dynamic rules
 *
 * @param {object} options - The options object
 * @param {boolean} [options.fromExtension=false] - Indicates whether the rules are coming from extensions
 * @return {CSSStyleSheet} The dynamic stylesheet
 */
function getDynamicStyleSheet({ fromExtension = false } = {}) {
    if (fromExtension) {
        if (!dynamicExtensionStyleSheet) {
            const styleSheetElement = document.createElement('style');
            styleSheetElement.setAttribute('id', 'dynamic-extension-styles');
            document.head.appendChild(styleSheetElement);
            dynamicExtensionStyleSheet = styleSheetElement.sheet;
        }
        return dynamicExtensionStyleSheet;
    } else {
        if (!dynamicStyleSheet) {
            const styleSheetElement = document.createElement('style');
            styleSheetElement.setAttribute('id', 'dynamic-styles');
            document.head.appendChild(styleSheetElement);
            dynamicStyleSheet = styleSheetElement.sheet;
        }
        return dynamicStyleSheet;
    }
}

function processExistingStylesheets() {
    const queue = Array.from(document.styleSheets);
    let cursor = 0;

    /** @param {{ timeRemaining?: () => number }} [deadline] */
    const drainChunk = (deadline) => {
        const start = performance.now();
        while (cursor < queue.length) {
            const sheet = queue[cursor++];
            try {
                applyDynamicFocusStyles(sheet, { fromExtension: isExtensionStylesheetHref(sheet.href) });
            } catch (e) {
                console.warn('Failed to process stylesheet on initial load:', e);
            }
            const elapsed = performance.now() - start;
            const remaining = typeof deadline?.timeRemaining === 'function' ? deadline.timeRemaining() : 12 - elapsed;
            if (elapsed >= 10 || remaining <= 4) {
                break;
            }
        }
        if (cursor < queue.length) {
            scheduleChunk();
        }
    };

    const scheduleChunk = () => {
        if (typeof requestIdleCallback === 'function') {
            // Omit short timeout so style mirroring yields to active user gestures (scrolling, typing).
            requestIdleCallback(drainChunk);
        } else {
            setTimeout(() => drainChunk(), 32);
        }
    };

    scheduleChunk();
}

/**
 * Initializes dynamic styles for ST
 */
export function initDynamicStyles() {
    // Start observing the head for any new added stylesheets
    observer.observe(document.head, {
        childList: true,
        subtree: true,
    });

    // Defer the initial stylesheet scan to chunked idle slices so neither cold startup
    // nor interactive scroll frames incur a long task.
    processExistingStylesheets();
}
