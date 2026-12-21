/**
 * Centralized document-level `input` dispatcher that avoids jQuery Sizzle's
 * 50-entry FIFO selector cache thrash while preserving jQuery `.trigger('input')`
 * compatibility and `this`/extraArgs semantics.
 */

const SIMPLE_ID_RE = /^#([A-Za-z0-9_-]+)$/;
const SIMPLE_CLASS_RE = /^\.([A-Za-z0-9_-]+)$/;

/** @type {Map<string, Function[]>} */
const idHandlers = new Map();
/** @type {Map<string, Function[]>} */
const classHandlers = new Map();
/** @type {Array<{ selector: string, handler: Function }>} */
const selectorHandlers = [];

let installed = false;

function invokeHandler(handler, matchedElement, args) {
    const event = args[0];
    const prevCurrentTarget = event.currentTarget;
    event.currentTarget = matchedElement;
    try {
        const result = handler.apply(matchedElement, args);
        if (result === false) {
            event.preventDefault();
            event.stopPropagation();
        }
    } finally {
        event.currentTarget = prevCurrentTarget;
    }
}

function handleDocumentInput(event) {
    const target = event?.target;
    if (!(target instanceof Element)) {
        return;
    }

    const args = arguments;

    const id = target.id;
    if (id) {
        const handlers = idHandlers.get(id);
        if (handlers) {
            for (const handler of handlers) {
                invokeHandler(handler, target, args);
                if (event.isImmediatePropagationStopped?.()) {
                    return;
                }
            }
        }
    }

    if (classHandlers.size > 0 && target.classList && target.classList.length > 0) {
        let invoked = null;
        for (const className of target.classList) {
            const handlers = classHandlers.get(className);
            if (!handlers) {
                continue;
            }
            for (const handler of handlers) {
                if (invoked?.has(handler)) {
                    continue;
                }
                if (!invoked) {
                    invoked = new Set();
                }
                invoked.add(handler);
                invokeHandler(handler, target, args);
                if (event.isImmediatePropagationStopped?.()) {
                    return;
                }
            }
        }
    }

    if (selectorHandlers.length > 0) {
        for (const entry of selectorHandlers) {
            const matched = target.matches(entry.selector) ? target : target.closest(entry.selector);
            if (!matched) {
                continue;
            }
            invokeHandler(entry.handler, matched, args);
            if (event.isImmediatePropagationStopped?.()) {
                return;
            }
        }
    }
}

function ensureInstalled() {
    if (installed) {
        return;
    }
    installed = true;
    // Register a single selectorless jQuery listener so jQuery skips Sizzle completely
    // while still receiving both native input events and jQuery `.trigger('input')`.
    jQuery(document).on('input', handleDocumentInput);
}

/**
 * Registers a document-level `input` handler routed through O(1) ID/class lookup
 * or native `Element.matches`/`closest` fallback instead of jQuery Sizzle delegation.
 *
 * @param {string} selector Comma-separated CSS selector(s).
 * @param {Function} handler jQuery-compatible event handler (`this` = matched element).
 */
export function onDocumentInput(selector, handler) {
    ensureInstalled();
    const parts = String(selector).split(',');
    const complexParts = [];

    for (const rawPart of parts) {
        const part = rawPart.trim();
        if (!part) {
            continue;
        }
        const idMatch = SIMPLE_ID_RE.exec(part);
        if (idMatch) {
            const id = idMatch[1];
            let list = idHandlers.get(id);
            if (!list) {
                list = [];
                idHandlers.set(id, list);
            }
            list.push(handler);
            continue;
        }
        const classMatch = SIMPLE_CLASS_RE.exec(part);
        if (classMatch) {
            const className = classMatch[1];
            let list = classHandlers.get(className);
            if (!list) {
                list = [];
                classHandlers.set(className, list);
            }
            list.push(handler);
            continue;
        }
        complexParts.push(part);
    }

    if (complexParts.length > 0) {
        selectorHandlers.push({ selector: complexParts.join(', '), handler });
    }
}
