// @ts-check

import { createRandomId } from '../../kernel/random-id.js';

const FETCH_ID = 'X-TauriTavern-Fetch-Id';
const MAX_PENDING_REWRITES = 32;
/** @type {Map<string, string>} */
const pending = new Map();

/**
 * Stores the original request body under `id`, evicting the oldest entry if the map
 * exceeds `MAX_PENDING_REWRITES` so long-lived streaming continuations stay observable
 * without unbounded memory growth.
 * @param {string} id
 * @param {string} body
 */
function rememberPending(id, body) {
    pending.delete(id);
    pending.set(id, body);
    while (pending.size > MAX_PENDING_REWRITES) {
        const oldest = pending.keys().next().value;
        if (oldest === undefined) break;
        pending.delete(oldest);
    }
}

/**
 * Keep the original string while the request (and any streaming anti-truncation
 * continuations sharing its fetch ID) can still reach the host route.
 * @param {RequestInit & { body: string, headers?: HeadersInit }} init
 */
export async function fetchChatCompletion(init) {
    const id = createRandomId();
    /** @type {HeadersInit} */
    let headers;
    if (init.headers instanceof Headers) {
        headers = new Headers(init.headers);
        headers.set(FETCH_ID, id);
    } else if (Array.isArray(init.headers)) {
        headers = [...init.headers, [FETCH_ID, id]];
    } else {
        headers = { ...(init.headers ?? {}), [FETCH_ID]: id };
    }
    rememberPending(id, init.body);
    let keepForStream = false;
    try {
        const response = await fetch('/api/backends/chat-completions/generate', { ...init, headers });
        if (response?.ok && response.body) {
            keepForStream = true;
            const signal = init.signal;
            if (signal) {
                if (signal.aborted) {
                    pending.delete(id);
                } else {
                    signal.addEventListener('abort', () => pending.delete(id), { once: true });
                }
            }
        }
        return response;
    } finally {
        if (!keepForStream) {
            pending.delete(id);
        }
    }
}

/**
 * Safely collects header `[key, value]` pairs without throwing on non-ByteString values.
 * @param {HeadersInit | undefined} headers
 * @returns {[string, string][]}
 */
function safeHeaderEntries(headers) {
    if (!headers) return [];
    if (headers instanceof Headers) {
        return Array.from(headers.entries());
    }
    try {
        return Array.from(new Headers(headers).entries());
    } catch {
        if (Array.isArray(headers)) {
            return headers
                .filter(entry => Array.isArray(entry) && entry.length >= 2)
                .map(([key, value]) => [String(key), String(value ?? '')]);
        }
        if (typeof headers === 'object') {
            return Object.entries(headers).map(([key, value]) => [String(key), String(value ?? '')]);
        }
        return [];
    }
}

/**
 * @param {HeadersInit | undefined} headers
 * @param {string} name
 * @returns {string | null}
 */
function readHeaderCaseInsensitive(headers, name) {
    if (!headers) return null;
    if (headers instanceof Headers) {
        return headers.get(name);
    }
    const target = name.toLowerCase();
    for (const [key, value] of safeHeaderEntries(headers)) {
        if (key.toLowerCase() === target) {
            return value;
        }
    }
    return null;
}

/** @param {unknown} value */
function jsonKey(value) {
    return JSON.stringify(value, (_, item) => {
        if (!item || typeof item !== 'object' || Array.isArray(item)) return item;
        return Object.fromEntries(Object.keys(item).sort().map(key => [key, item[key]]));
    });
}

/**
 * Align unchanged messages by longest common subsequence. Only compare the
 * changed middle; bound the table when a plugin replaces an entire history.
 * @param {unknown[]} before
 * @param {unknown[]} after
 */
function messageChanges(before, after) {
    const a = before.map(jsonKey);
    const b = after.map(jsonKey);
    let start = 0;
    while (start < a.length && start < b.length && a[start] === b[start]) start++;
    let i = a.length;
    let j = b.length;
    while (i > start && j > start && a[i - 1] === b[j - 1]) {
        i--;
        j--;
    }
    const width = j - start + 1;
    const cells = (i - start + 1) * width;
    const lengths = cells <= 1_000_000 && i > start && j > start ? new Uint32Array(cells) : null;
    if (lengths) {
        for (let x = start; x < i; x++) {
            for (let y = start; y < j; y++) {
                const k = (x - start + 1) * width + y - start + 1;
                lengths[k] = a[x] === b[y]
                    ? (lengths[k - width - 1] ?? 0) + 1
                    : Math.max(lengths[k - 1] ?? 0, lengths[k - width] ?? 0);
            }
        }
    }

    // Pair replacements within a gap before counting additions and removals.
    let unchanged = start + a.length - i;
    let messagesModified = 0;
    let left = i;
    let right = j;
    while (i > start && j > start) {
        const k = (i - start) * width + j - start;
        if (a[i - 1] === b[j - 1]) {
            messagesModified += Math.min(left - i, right - j);
            unchanged++;
            left = --i;
            right = --j;
        } else if (!lengths) {
            i--;
            j--;
        } else if ((lengths[k - width] ?? 0) >= (lengths[k - 1] ?? 0)) {
            i--;
        } else {
            j--;
        }
    }
    messagesModified += Math.min(left - start, right - start);
    return {
        beforeMessageCount: before.length,
        afterMessageCount: after.length,
        messagesAdded: after.length - unchanged - messagesModified,
        messagesRemoved: before.length - unchanged - messagesModified,
        messagesModified,
    };
}

/**
 * @param {unknown} name
 * @param {string[]} sensitive
 * @returns {name is string}
 */
function safeName(name, sensitive) {
    return typeof name === 'string' && /^[\w./:@+-]{1,160}$/.test(name)
        && !/^(sk-|AIza|eyJ|gh[pousr]_|Bearer)/i.test(name)
        && !sensitive.some(value => value.includes(name));
}

/**
 * Reads rewrite metadata for a request without deleting `id`, so plugins that issue
 * retries or streaming continuations with the same fetch ID remain observable.
 * Never throws on malformed headers or non-JSON values.
 * @param {HeadersInit | undefined} headers
 * @param {unknown} rawBody
 * @param {Record<string, unknown>} payload
 * @returns {TauriTavernFetchRewriteTrace | undefined}
 */
export function takeFetchRewrite(headers, rawBody, payload) {
    if (!pending.size || !headers || typeof rawBody !== 'string') return;
    const id = readHeaderCaseInsensitive(headers, FETCH_ID);
    if (!id) return;
    const original = pending.get(id);
    if (original === undefined || original === rawBody) return;

    /** @type {Record<string, unknown>} */
    let before;
    try {
        const parsed = JSON.parse(original);
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return;
        before = parsed;
    } catch {
        return;
    }

    /** @type {string[]} */
    const sensitive = [];
    const headerRecord = Object.fromEntries(safeHeaderEntries(headers));
    for (const body of [before, payload, headerRecord]) {
        for (const [key, value] of Object.entries(body)) {
            if (value == null || typeof value === 'number' || typeof value === 'boolean') continue;
            if (/key|auth|token|password|secret|credential|headers|custom_include_body|proxy|cookie/i.test(key)) {
                const serialized = JSON.stringify(value);
                if (typeof serialized === 'string' && serialized.length > 0) {
                    sensitive.push(serialized);
                }
            }
        }
    }
    const fields = new Set([...Object.keys(before), ...Object.keys(payload)]);
    const counts = messageChanges(
        Array.isArray(before.messages) ? before.messages : [],
        Array.isArray(payload.messages) ? payload.messages : [],
    );
    const changedFields = [...fields].filter(key => {
        if (key.startsWith('_tauritavern_') || !safeName(key, sensitive)) return false;
        if (key === 'messages' && Array.isArray(before.messages) && Array.isArray(payload.messages)) {
            return counts.messagesAdded + counts.messagesRemoved + counts.messagesModified > 0;
        }
        return jsonKey(before[key]) !== jsonKey(payload[key]);
    });
    if (changedFields.length === 0 && counts.messagesAdded === 0 && counts.messagesRemoved === 0 && counts.messagesModified === 0) {
        return;
    }
    const encoder = new TextEncoder();
    const trace = {
        beforeBytes: encoder.encode(original).length,
        afterBytes: encoder.encode(rawBody).length,
        ...counts,
        changedFields,
    };
    if (!changedFields.includes('model')) return trace;
    return {
        ...trace,
        modelBefore: safeName(before.model, sensitive) ? before.model : null,
        modelAfter: safeName(payload.model, sensitive) ? payload.model : null,
    };
}
