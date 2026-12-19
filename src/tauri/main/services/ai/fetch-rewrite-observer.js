// @ts-check

import { createRandomId } from '../../kernel/random-id.js';

const FETCH_ID = 'X-TauriTavern-Fetch-Id';
/** @type {Map<string, string>} */
const pending = new Map();

/**
 * Keep the original string only until the host receives it or fetch settles.
 * @param {RequestInit & { body: string, headers: Record<string, string> }} init
 */
export async function fetchChatCompletion(init) {
    const id = createRandomId();
    init.headers[FETCH_ID] = id;
    pending.set(id, init.body);
    try {
        return await fetch('/api/backends/chat-completions/generate', init);
    } finally {
        pending.delete(id);
    }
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
 * @param {HeadersInit | undefined} headers
 * @param {unknown} rawBody
 * @param {Record<string, unknown>} payload
 * @returns {TauriTavernFetchRewriteTrace | undefined}
 */
export function takeFetchRewrite(headers, rawBody, payload) {
    if (!pending.size || !headers || typeof rawBody !== 'string') return;
    const id = /** @type {Record<string, string>} */ (headers)[FETCH_ID] ?? new Headers(headers).get(FETCH_ID);
    if (!id) return;
    const original = pending.get(id);
    pending.delete(id);
    if (original === undefined || original === rawBody) return;

    const before = /** @type {Record<string, unknown>} */ (JSON.parse(original));
    /** @type {string[]} */
    const sensitive = [];
    for (const body of [before, payload, Object.fromEntries(new Headers(headers))]) {
        for (const [key, value] of Object.entries(body)) {
            if (/key|auth|token|password|secret|credential|headers|custom_include_body|proxy|cookie/i.test(key) && typeof value !== 'number') {
                sensitive.push(JSON.stringify(value));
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
