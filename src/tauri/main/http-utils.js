import { createAbortError } from './kernel/abort-error.js';

const RESPONSE_KIND = Symbol('tt.responseKind');
const STREAM_BOUND_SIGNAL = Symbol('tt.streamBoundSignal');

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
 * Rehome FormData from patched same-origin windows into the current realm.
 * @param {unknown} value
 * @returns {FormData | null}
 */
function toCurrentRealmFormData(value) {
    if (value instanceof FormData) {
        return value;
    }

    if (getTypeTag(value) !== '[object FormData]') {
        return null;
    }

    let entries;
    try {
        entries = FormData.prototype.entries.call(value);
    } catch {
        return null;
    }

    const formData = new FormData();
    for (const [name, entry] of entries) {
        if (typeof entry === 'string') {
            formData.append(name, entry);
        } else {
            formData.append(name, entry, entry.name);
        }
    }

    return formData;
}

function isUrlSearchParamsLike(value) {
    return getTypeTag(value) === '[object URLSearchParams]';
}

function isBlobLike(value) {
    return getTypeTag(value) === '[object Blob]';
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
        if (input instanceof URL) {
            return input;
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

export async function getMethod(input, init) {
    return getMethodHint(input, init);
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
    const decode = text => mode === 'text' ? text : parseMaybeJson(text);
    let rawBody;

    if (init && Object.prototype.hasOwnProperty.call(init, 'body')) {
        rawBody = init.body;
    } else if (isRequestLike(input) && !['GET', 'HEAD'].includes(String(input.method).toUpperCase())) {
        rawBody = await input.clone().text();
    }

    if (rawBody === undefined || rawBody === null) {
        return null;
    }

    const formData = toCurrentRealmFormData(rawBody);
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
    const response = new Response(JSON.stringify(data), responseInit(status, 'application/json', statusText));
    response[RESPONSE_KIND] = 'materialized';
    return response;
}

/**
 * Attaches an AbortSignal to an already-materialized or owned-JSON Response
 * without allocating a TransformStream or forcing JSON re-serialization.
 *
 * @param {Response} response
 * @param {AbortSignal | null | undefined} signal
 * @returns {Response}
 */
export function attachAbortSignalToResponse(response, signal) {
    if (!signal || !response?.body) {
        return response;
    }

    // Already wrapped by streamResponse with the same signal: avoid double TransformStream nesting.
    if (response[STREAM_BOUND_SIGNAL] === signal) {
        return response;
    }

    const kind = response[RESPONSE_KIND];
    if (kind === 'materialized' || kind === 'owned-json') {
        for (const method of ['arrayBuffer', 'blob', 'bytes', 'formData', 'json', 'text']) {
            const read = response[method];
            if (typeof read !== 'function') continue;
            Object.defineProperty(response, method, {
                configurable: true,
                value: async () => {
                    if (signal.aborted) {
                        throw createAbortError();
                    }
                    const value = await read.call(response);
                    if (signal.aborted) {
                        throw createAbortError();
                    }
                    return value;
                },
            });
        }
        response[STREAM_BOUND_SIGNAL] = signal;
        return response;
    }

    return streamResponse(response.body, response, signal);
}

/**
 * A response whose body reads fail with the stream's own error, or with the abort reason once `signal` aborts;
 * Chromium would report either as TypeError('Failed to fetch'). A used or locked body still rejects at once, since
 * that read never reaches the stream. Piping keeps `signal` attached while a reader holds the body.
 *
 * `blob()` never lets the browser build a Blob from the stream: Chromium writes one to disk past 5 MB and reports
 * a failed write only as TypeError('Failed to fetch').
 */
export function streamResponse(stream, init, signal) {
    const { readable, writable } = new TransformStream();
    const failure = stream.pipeTo(writable, { signal }).then(() => null, error => error);
    const response = new Response(readable, init);
    if (signal) {
        response[STREAM_BOUND_SIGNAL] = signal;
    }
    for (const method of ['arrayBuffer', 'blob', 'bytes', 'formData', 'json', 'text']) {
        const read = method === 'blob' ? blobFromChunks : response[method];
        if (typeof read !== 'function') continue;
        Object.defineProperty(response, method, {
            configurable: true,
            value: () => response.bodyUsed || response.body.locked
                ? read.call(response)
                : read.call(response).catch(async (error) => { throw (await failure) ?? error; }),
        });
    }
    return response;
}

/** @this {Response} */
async function blobFromChunks() {
    // A partly read, released body is used but unlocked; reject as the native method does.
    if (this.bodyUsed) return Response.prototype.blob.call(this);
    const reader = this.body.getReader();
    const chunks = [];
    for (let chunk = await reader.read(); !chunk.done; chunk = await reader.read()) {
        chunks.push(chunk.value);
    }
    return new Blob(chunks, { type: this.headers.get('Content-Type') ?? '' });
}

/**
 * A JSON response whose `json()` resolves to `data` itself; any other body read serializes it.
 * `data` must be JSON-compatible and no longer referenced by the handler.
 */
export function ownedJsonResponse(data, status = 200, statusText) {
    let value = data;
    let cloned = false;
    const body = new ReadableStream({
        pull(controller) {
            controller.enqueue(new TextEncoder().encode(JSON.stringify(value)));
            controller.close();
        },
    }, { highWaterMark: 0 });
    const response = new Response(body, responseInit(status, 'application/json', statusText));
    // Clones share the body bytes, so a cloned response parses like any other.
    response.clone = () => {
        cloned = true;
        return Response.prototype.clone.call(response);
    };
    response.json = async () => {
        if (cloned) {
            return Response.prototype.json.call(response);
        }
        if (response.bodyUsed) {
            throw new TypeError('Body has already been consumed.');
        }
        await response.body.cancel();
        const result = value;
        value = undefined;
        return result;
    };
    response[RESPONSE_KIND] = 'owned-json';
    return response;
}

export function safeResponseStatusText(value) {
    const text = String(value || '').trim();
    return /^[\x20-\x7E]*$/.test(text) ? text : '';
}

export function textResponse(text, status = 200, statusText) {
    const response = new Response(String(text), responseInit(status, 'text/plain; charset=utf-8', statusText));
    response[RESPONSE_KIND] = 'materialized';
    return response;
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
