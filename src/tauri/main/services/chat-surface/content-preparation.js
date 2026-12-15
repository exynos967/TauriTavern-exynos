// @ts-check

/**
 * Display inputs are scalar. Retain the strings themselves, not a second serialized copy.
 * @param {any} message
 */
function captureContentVersion(message) {
    const { mes, name, is_user, is_system, role } = message;
    const swipe = message.swipe_id ?? 0;
    const display = message.extra?.display_text;
    const type = message.extra?.type;
    const systemUi = message.extra?.uses_system_ui;
    return () => mes === message.mes && swipe === (message.swipe_id ?? 0)
        && display === message.extra?.display_text && type === message.extra?.type
        && systemUi === message.extra?.uses_system_ui && name === message.name
        && is_user === message.is_user && is_system === message.is_system && role === message.role;
}

/**
 * A translation or swipe may change the source while a batch yields. Let
 * the regular synchronous materializer format only those messages again.
 * @param {any[]} messages
 * @param {number[]} messageIds
 * @param {(id: number) => number | undefined} [getMessageDepth]
 */
export function captureBatchSources(messages, messageIds, getMessageDepth) {
    const sources = messageIds.map(id => ({
        id, message: messages[id], depth: getMessageDepth?.(id), unchanged: captureContentVersion(messages[id]),
    }));
    return (/** @type {Map<number, any>} */ options) => {
        // A new reply can change depth-sensitive regexes without changing the source message.
        /** @type {Set<number>} */
        const stale = new Set();
        for (const { id, message, depth, unchanged } of sources) {
            const retained = messages[id] === message;
            if (retained && unchanged() && depth === getMessageDepth?.(id)) continue;
            options.delete(id);
            if (retained) stale.add(id);
        }
        return stale;
    };
}

/**
 * Display results belong to messages, independently of their DOM residency.
 *
 * @param {{
 *   getMessages: () => any[];
 *   formatMessage: (message: any, messageId: number) => string;
 *   commit: (messageId: number, html: string) => void;
 *   refresh: () => Promise<unknown>;
 *   onFault: (error: Error) => void;
 * }} deps
 */
export function createContentPreparation({ getMessages, formatMessage, commit, refresh, onFault }) {
    /** @type {Array<{ id: string; prepare: (context: any, renderBase: () => Promise<string>) => string | Promise<string> }>} */
    const processors = [];
    /** @type {WeakMap<object, any>} */
    let results = new WeakMap();
    let transientMessages = new WeakSet();
    const pending = new Set();
    let started = false;
    // One queue supports stateful templates; parallelize only with isolated evaluation contexts.
    let queue = Promise.resolve();

    /** @param {any} message */
    function invalidate(message) {
        results.get(message)?.abort.abort();
        results.delete(message);
    }

    /** @param {any} message @param {boolean} transient */
    function setTransient(message, transient) {
        transient ? transientMessages.add(message) : transientMessages.delete(message);
        if (transient && results.get(message)?.html === null) {
            invalidate(message);
        }
    }

    function clearResults() {
        for (const entry of pending) {
            entry.abort.abort();
        }
        results = new WeakMap();
    }

    /** @param {any} definition */
    function register(definition) {
        if (started) {
            throw new Error('ChatSurface content processors must register before the first projection');
        }
        if (typeof definition?.id !== 'string' || !definition.id.trim() || typeof definition.prepare !== 'function') {
            throw new TypeError('ChatSurface content processor requires an id and prepare function');
        }
        if (processors.some(processor => processor.id === definition.id)) {
            throw new Error(`ChatSurface content processor already registered: ${definition.id}`);
        }
        processors.push({ id: definition.id, prepare: definition.prepare });
        return Object.freeze({
            async refresh() {
                clearResults();
                await refresh();
            },
        });
    }

    /** @param {any} message @param {number} messageId @param {string} source */
    function start(message, messageId, source) {
        invalidate(message);
        const entry = { message, messageId, unchanged: captureContentVersion(message), source, html: /** @type {string | null} */ (null), abort: new AbortController(), promise: queue };
        results.set(message, entry);
        pending.add(entry);
        const current = () => !entry.abort.signal.aborted
            && results.get(message) === entry
            && getMessages()[messageId] === message;

        entry.promise = queue.then(async () => {
            if (!current()) {
                return;
            }
            const context = Object.freeze({ message, mesid: messageId, signal: entry.abort.signal });
            /** @param {number} index @returns {Promise<string>} */
            async function render(index) {
                const processor = processors[index];
                if (!processor) {
                    if (!entry.unchanged()) {
                        const base = document.createElement('div');
                        base.innerHTML = formatMessage(message, messageId);
                        entry.source = base.innerHTML;
                        entry.unchanged = captureContentVersion(message);
                    }
                    return entry.source;
                }
                try {
                    /** @type {Promise<string> | undefined} */
                    let base;
                    const html = await processor.prepare(context, () => base ??= render(index + 1));
                    if (typeof html !== 'string') {
                        throw new TypeError('prepare must return an HTML string');
                    }
                    return html;
                } catch (cause) {
                    const error = /** @type {Error & { cause?: unknown }} */ (
                        new Error(`ChatSurface content processor ${processor.id} failed for message ${messageId}`)
                    );
                    error.cause = cause;
                    throw error;
                }
            }
            const html = await render(0);
            if (current() && entry.unchanged()) {
                entry.html = html;
                commit(messageId, html);
            }
        }).catch(error => {
            if (current()) {
                onFault(error);
                throw error;
            }
        }).finally(() => pending.delete(entry));
        // Keep the queue usable after a failed epoch; callers still receive entry.promise's rejection.
        queue = entry.promise.catch(() => {});
        return entry;
    }

    /** @param {{ message: any; messageId: number; content: HTMLElement; transient?: boolean }} input */
    function prepare({ message, messageId, content, transient }) {
        started = true;
        if (transient !== undefined) {
            setTransient(message, transient);
        }
        if (transientMessages.has(message)) {
            content.removeAttribute('aria-busy');
            return false;
        }
        if (processors.length === 0) {
            return true;
        }
        let entry = results.get(message);
        const source = content.innerHTML;
        if (!entry || entry.abort.signal.aborted || !entry.unchanged() || entry.source !== source
            || (entry.html === null && entry.messageId !== messageId)) {
            entry = start(message, messageId, source);
        }
        if (entry.html !== null) {
            content.innerHTML = entry.html;
            content.removeAttribute('aria-busy');
            return true;
        }
        content.replaceChildren();
        content.setAttribute('aria-busy', 'true');
        return false;
    }

    /** @param {number[]} messageIds */
    async function ready(messageIds) {
        await Promise.all(messageIds.map(messageId => results.get(getMessages()[messageId])?.promise));
    }

    return Object.freeze({
        register, prepare, ready, setTransient,
        /** @param {any[]} messages */
        reconcile(messages) {
            for (const entry of pending) {
                if (messages[entry.messageId] !== entry.message) {
                    entry.abort.abort();
                }
            }
        },
        reset() {
            clearResults();
            transientMessages = new WeakSet();
        },
        isTransient: /** @param {any} message */ message => transientMessages.has(message),
    });
}
