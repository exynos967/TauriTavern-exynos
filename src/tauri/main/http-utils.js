import {
    attachAbortSignalToResponse,
    streamResponse,
} from './abortable-response.js';

export { attachAbortSignalToResponse, streamResponse };

function getTypeTag(value) {
    return Object.prototype.toString.call(value);
}

function isRequestLike(value) {
    if (!value || typeof value !== 'object') {
        return false;
    }

    return typeof value.url === 'string'
        && typeof value.method === 'string'
        && typeof value.clone === 'function';
}

/**
 * Rehomes a cross-realm `File` or `Blob` into the current realm so host
 * `instanceof Blob` / `instanceof File` checks succeed reliably.
 * @param {any} entry
 * @returns {Promise<Blob>}
 */
async function toCurrentRealmBlobOrFile(entry) {
    if (entry instanceof Blob) {
        return entry;
    }

    const bytes = await entry.arrayBuffer();
    const type = typeof entry.type === 'string' ? entry.type : '';
    const tag = getTypeTag(entry);
    if ((tag === '[object File]' || typeof entry.name === 'string') && typeof File === 'function') {
        const lastModified = typeof entry.lastModified === 'number' ? entry.lastModified : Date.now();
        return new File([bytes], String(entry.name ?? 'blob'), { type, lastModified });
    }
    return new Blob([bytes], { type });
}

/**
 * Rehome FormData (and any cross-realm File/Blob entries) from patched same-origin
 * windows into the current realm without invoking cross-realm WebIDL prototype methods.
 * @param {unknown} value
 * @returns {Promise<FormData | null>}
 */
async function toCurrentRealmFormData(value) {
    const isSameRealmFormData = value instanceof FormData;
    if (!isSameRealmFormData && getTypeTag(value) !== '[object FormData]') {
        return null;
    }

    if (typeof value?.entries !== 'function') {
        return null;
    }

    let entries;
    try {
        entries = Array.from(value.entries());
    } catch {
        return null;
    }

    if (isSameRealmFormData && entries.every(([, entry]) => typeof entry === 'string' || entry instanceof Blob)) {
        return value;
    }

    const formData = new FormData();
    for (const [name, entry] of entries) {
        if (typeof entry === 'string') {
            formData.append(name, entry);
        } else if (entry instanceof Blob || isBlobLike(entry)) {
            const rehomed = await toCurrentRealmBlobOrFile(entry);
            if (typeof entry.name === 'string') {
                formData.append(name, rehomed, entry.name);
            } else {
                formData.append(name, rehomed);
            }
        } else {
            formData.append(name, String(entry));
        }
    }

    return formData;
}

function isUrlSearchParamsLike(value) {
    return getTypeTag(value) === '[object URLSearchParams]';
}

function isBlobLike(value) {
    const tag = getTypeTag(value);
    return tag === '[object Blob]' || tag === '[object File]';
}

function isArrayBufferLike(value) {
    return getTypeTag(value) === '[object ArrayBuffer]';
}

function resolveBaseUrl(baseUrl) {
    return String(baseUrl || window.location.origin);
}

export function toUrl(input, baseUrl = window.location.origin) {
    const resolvedBaseUrl = resolveBaseUrl(baseUrl);
    try {
        if (input instanceof URL || getTypeTag(input) === '[object URL]') {
            return new URL(input.href);
        }

        if (isRequestLike(input)) {
            return new URL(input.url, resolvedBaseUrl);
        }

        if (typeof input === 'string') {
            return new URL(input, resolvedBaseUrl);
        }
    } catch {
        return null;
    }

    return null;
}

export function getMethodHint(input, init) {
    if (init?.method) {
        return String(init.method).toUpperCase();
    }

    if (isRequestLike(input)) {
        return String(input.method || 'GET').toUpperCase();
    }

    return 'GET';
}

/**
 * The standard request a native fetch would send: forbidden headers dropped, Content-Type derived from the body.
 * @param {URL} url
 * @param {RequestInfo | URL} input
 * @param {RequestInit} init
 */
export function toRequest(url, input, init) {
    return new Request(isRequestLike(input) ? input : url, init);
}

/**
 * Reads a routed request body as its route declares: `json` parses it like Express's JSON and urlencoded
 * parsers, `text` keeps the text, and `none` leaves the request to the route.
 */
export async function readRequestBody(input, init, mode = 'json') {
    if (mode === 'none') {
        return null;
    }
    const type = new Headers(init?.headers ?? input?.headers).get('Content-Type')?.split(';')[0].trim().toLowerCase();
    const decode = text => {
        if (mode === 'text') return text;
        if (type === 'application/x-www-form-urlencoded') return Object.fromEntries(new URLSearchParams(text));
        return parseMaybeJson(text);
    };
    let rawBody;

    if (init && Object.prototype.hasOwnProperty.call(init, 'body')) {
        rawBody = init.body;
    } else if (isRequestLike(input) && !['GET', 'HEAD'].includes(String(input.method).toUpperCase())) {
        const request = input.clone();
        rawBody = type === 'multipart/form-data' ? await request.formData() : await request.text();
    }

    if (rawBody === undefined || rawBody === null) {
        return null;
    }

    const formData = await toCurrentRealmFormData(rawBody);
    if (formData) {
        return formData;
    }

    if (typeof rawBody === 'string') {
        return decode(rawBody);
    }

    if (isUrlSearchParamsLike(rawBody)) {
        return Object.fromEntries(rawBody.entries());
    }

    if (isBlobLike(rawBody)) {
        const text = await rawBody.text();
        return decode(text);
    }

    if (ArrayBuffer.isView(rawBody) || isArrayBufferLike(rawBody)) {
        const bytes = isArrayBufferLike(rawBody)
            ? new Uint8Array(rawBody)
            : new Uint8Array(rawBody.buffer, rawBody.byteOffset, rawBody.byteLength);
        const text = new TextDecoder('utf-8', { fatal: mode === 'text' }).decode(bytes);
        return decode(text);
    }

    return rawBody;
}

export function parseMaybeJson(value) {
    const text = String(value || '').trim();
    if (!text) {
        return {};
    }

    try {
        return JSON.parse(text);
    } catch {
        return text;
    }
}

export function jsonResponse(data, status = 200, statusText) {
    return new Response(JSON.stringify(data), responseInit(status, 'application/json', statusText));
}

export function safeResponseStatusText(value) {
    const text = String(value || '').trim();
    return /^[\x20-\x7E]*$/.test(text) ? text : '';
}

export function textResponse(text, status = 200, statusText) {
    return new Response(String(text), responseInit(status, 'text/plain; charset=utf-8', statusText));
}

function responseInit(status, contentType, statusText) {
    const init = {
        status,
        headers: {
            'Content-Type': contentType,
        },
    };
    const safeStatusText = safeResponseStatusText(statusText);

    if (safeStatusText) {
        init.statusText = safeStatusText;
    }

    return init;
}
