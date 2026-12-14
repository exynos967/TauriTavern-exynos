import { createAbortError } from './kernel/abort-error.js';

const ABORT_BINDER = Symbol('tt.abortBinder');
const STREAM_BOUND_SIGNAL = Symbol('tt.streamBoundSignal');
const BODY_READ_METHODS = ['arrayBuffer', 'blob', 'bytes', 'formData', 'json', 'text'];
const textEncoder = new TextEncoder();

/** @param {AbortSignal | null | undefined} signal */
function abortErrorForSignal(signal) {
    return signal?.reason !== undefined ? signal.reason : createAbortError();
}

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

/**
 * Builds a lazy UTF-8 Response whose stream, independent clones, and convenience readers all honor
 * a later `attachAbortSignalToResponse(response, signal)` call without allocating a TransformStream.
 * Consuming one branch never disarms abort handling for unconsumed clones.
 *
 * @param {() => string} getText
 * @param {ResponseInit} init
 * @param {{ ownedValue?: { get: () => unknown; take: () => unknown; clear: () => void } }} [options]
 * @returns {Response}
 */
function createAbortablePayloadResponse(getText, init, options = {}) {
    /** @type {string | null} */
    let materializedText = null;
    /** @type {AbortSignal | null} */
    let boundSignal = null;
    /** @type {(() => void) | null} */
    let sharedAbortListener = null;
    let cloned = false;
    /** @type {Set<() => void>} */
    const activeBranchAborters = new Set();

    const getSerializedText = () => {
        if (materializedText === null) {
            materializedText = getText();
        }
        return materializedText;
    };

    const detachSharedAbortListener = () => {
        if (boundSignal && sharedAbortListener) {
            boundSignal.removeEventListener('abort', sharedAbortListener);
            sharedAbortListener = null;
        }
    };

    const fireAllBranchAborts = () => {
        detachSharedAbortListener();
        options.ownedValue?.clear();
        for (const abortBranch of Array.from(activeBranchAborters)) {
            abortBranch();
        }
    };

    const ensureSharedAbortListener = () => {
        if (!boundSignal || sharedAbortListener || activeBranchAborters.size === 0) {
            return;
        }
        if (boundSignal.aborted) {
            fireAllBranchAborts();
            return;
        }
        sharedAbortListener = () => fireAllBranchAborts();
        boundSignal.addEventListener('abort', sharedAbortListener, { once: true });
    };

    /** @param {AbortSignal} signal */
    const bindSharedSignal = (signal) => {
        if (boundSignal === signal) {
            return;
        }
        detachSharedAbortListener();
        boundSignal = signal;
        if (signal.aborted) {
            fireAllBranchAborts();
        } else {
            ensureSharedAbortListener();
        }
    };

    /** @param {boolean} allowOwnedJson @returns {Response} */
    const createBranch = (allowOwnedJson) => {
        /** @type {ReadableStreamDefaultController<Uint8Array> | null} */
        let branchController = null;
        let branchSettled = false;

        const unregisterBranch = () => {
            activeBranchAborters.delete(errorBranchWithAbort);
            if (activeBranchAborters.size === 0) {
                detachSharedAbortListener();
            }
        };

        const errorBranchWithAbort = () => {
            if (branchSettled || !boundSignal) {
                return;
            }
            branchSettled = true;
            unregisterBranch();
            try {
                branchController?.error(abortErrorForSignal(boundSignal));
            } catch {
                // Branch stream was already closed or errored.
            }
        };

        const body = new ReadableStream({
            start(controller) {
                branchController = controller;
                if (boundSignal?.aborted) {
                    branchSettled = true;
                    unregisterBranch();
                    controller.error(abortErrorForSignal(boundSignal));
                }
            },
            pull(controller) {
                if (boundSignal?.aborted) {
                    branchSettled = true;
                    unregisterBranch();
                    controller.error(abortErrorForSignal(boundSignal));
                    return;
                }
                branchSettled = true;
                unregisterBranch();
                controller.enqueue(textEncoder.encode(getSerializedText()));
                controller.close();
            },
            cancel() {
                branchSettled = true;
                unregisterBranch();
                if (activeBranchAborters.size === 0) {
                    options.ownedValue?.clear();
                }
            },
        }, { highWaterMark: 0 });

        if (!branchSettled) {
            activeBranchAborters.add(errorBranchWithAbort);
            ensureSharedAbortListener();
        }

        const target = new Response(body, init);
        if (boundSignal) {
            target[STREAM_BOUND_SIGNAL] = boundSignal;
        }

        const nativeClone = Response.prototype.clone;
        target.clone = () => {
            if (target.bodyUsed || target.body?.locked) {
                return nativeClone.call(target);
            }
            if (!cloned && options.ownedValue) {
                getSerializedText();
                options.ownedValue.clear();
            }
            cloned = true;
            return createBranch(false);
        };

        for (const method of BODY_READ_METHODS) {
            const nativeRead = Response.prototype[method];
            if (typeof nativeRead !== 'function') {
                continue;
            }
            Object.defineProperty(target, method, {
                configurable: true,
                value: async () => {
                    if (target.bodyUsed || target.body?.locked) {
                        return nativeRead.call(target);
                    }
                    if (boundSignal?.aborted) {
                        errorBranchWithAbort();
                        throw abortErrorForSignal(boundSignal);
                    }
                    if (method === 'json' && allowOwnedJson && !cloned && options.ownedValue) {
                        const result = options.ownedValue.take();
                        branchSettled = true;
                        unregisterBranch();
                        await target.body?.cancel();
                        if (boundSignal?.aborted) {
                            throw abortErrorForSignal(boundSignal);
                        }
                        return result;
                    }
                    try {
                        const value = await nativeRead.call(target);
                        if (boundSignal?.aborted) {
                            throw abortErrorForSignal(boundSignal);
                        }
                        return value;
                    } catch (error) {
                        if (boundSignal?.aborted) {
                            throw abortErrorForSignal(boundSignal);
                        }
                        throw error;
                    }
                },
            });
        }

        target[ABORT_BINDER] = (/** @type {AbortSignal} */ signal) => {
            bindSharedSignal(signal);
            target[STREAM_BOUND_SIGNAL] = signal;
            return target;
        };

        return target;
    };

    return createBranch(Boolean(options.ownedValue));
}

export function jsonResponse(data, status = 200, statusText) {
    const serialized = JSON.stringify(data);
    return createAbortablePayloadResponse(
        () => serialized,
        responseInit(status, 'application/json', statusText),
    );
}

/**
 * Attaches an AbortSignal to a Response so body streams, clones, and convenience readers
 * consistently reject on abort without allocating a TransformStream for materialized or
 * owned-JSON responses.
 *
 * @param {Response} response
 * @param {AbortSignal | null | undefined} signal
 * @returns {Response}
 */
export function attachAbortSignalToResponse(response, signal) {
    if (!signal || !response?.body) {
        return response;
    }

    // Already bound to the same signal: avoid double TransformStream nesting.
    if (response[STREAM_BOUND_SIGNAL] === signal) {
        return response;
    }

    const bindAbort = response[ABORT_BINDER];
    if (typeof bindAbort === 'function') {
        return bindAbort(signal);
    }

    return streamResponse(response.body, response, signal);
}

/**
 * Wraps a branch ReadableStream so an unconsumed clone still rejects on abort even after another
 * branch has already drained the shared tee source.
 *
 * @param {() => ReadableStream<Uint8Array>} getSource
 * @param {AbortSignal} signal
 * @param {Promise<unknown>} failure
 * @returns {ReadableStream<Uint8Array>}
 */
function abortGatedBranchStream(getSource, signal, failure) {
    /** @type {ReadableStreamDefaultReader<Uint8Array> | null} */
    let reader = null;
    /** @type {(() => void) | null} */
    let onAbort = null;
    let settled = false;

    const cleanup = () => {
        if (onAbort) {
            signal.removeEventListener('abort', onAbort);
            onAbort = null;
        }
    };

    return new ReadableStream({
        start(controller) {
            const abortNow = () => {
                if (settled) return;
                settled = true;
                cleanup();
                if (reader) {
                    void reader.cancel(abortErrorForSignal(signal)).catch(() => {});
                } else {
                    void getSource().cancel(abortErrorForSignal(signal)).catch(() => {});
                }
                try {
                    controller.error(abortErrorForSignal(signal));
                } catch {
                    // Already closed or errored.
                }
            };
            if (signal.aborted) {
                abortNow();
                return;
            }
            onAbort = abortNow;
            signal.addEventListener('abort', onAbort, { once: true });
        },
        async pull(controller) {
            if (signal.aborted) {
                settled = true;
                cleanup();
                controller.error(abortErrorForSignal(signal));
                return;
            }
            reader ??= getSource().getReader();
            try {
                const { done, value } = await reader.read();
                if (signal.aborted) {
                    settled = true;
                    cleanup();
                    controller.error(abortErrorForSignal(signal));
                    return;
                }
                if (done) {
                    settled = true;
                    cleanup();
                    controller.close();
                    return;
                }
                controller.enqueue(value);
            } catch (error) {
                settled = true;
                cleanup();
                if (signal.aborted) {
                    controller.error(abortErrorForSignal(signal));
                    return;
                }
                controller.error((await failure) ?? error);
            }
        },
        cancel(reason) {
            settled = true;
            cleanup();
            return reader ? reader.cancel(reason) : getSource().cancel(reason);
        },
    }, { highWaterMark: 0 });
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

    /** @param {ReadableStream<Uint8Array>} branchSource @returns {Response} */
    const buildStreamBranch = (branchSource) => {
        let teeSource = branchSource;
        const body = signal
            ? abortGatedBranchStream(() => teeSource, signal, failure)
            : branchSource;
        const response = new Response(body, init);
        if (signal) {
            response[STREAM_BOUND_SIGNAL] = signal;
            const nativeClone = Response.prototype.clone;
            response.clone = () => {
                if (response.bodyUsed || response.body?.locked) {
                    return nativeClone.call(response);
                }
                const [left, right] = teeSource.tee();
                teeSource = left;
                return buildStreamBranch(right);
            };
        }
        for (const method of BODY_READ_METHODS) {
            const read = method === 'blob' ? blobFromChunks : Response.prototype[method];
            if (typeof read !== 'function') continue;
            Object.defineProperty(response, method, {
                configurable: true,
                value: async () => {
                    if (response.bodyUsed || response.body?.locked) {
                        return read.call(response);
                    }
                    if (signal?.aborted) {
                        throw abortErrorForSignal(signal);
                    }
                    try {
                        const result = await read.call(response);
                        if (signal?.aborted) {
                            throw abortErrorForSignal(signal);
                        }
                        return result;
                    } catch (error) {
                        if (signal?.aborted) {
                            throw abortErrorForSignal(signal);
                        }
                        throw (await failure) ?? error;
                    }
                },
            });
        }
        return response;
    };

    return buildStreamBranch(readable);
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
    return createAbortablePayloadResponse(
        () => JSON.stringify(value),
        responseInit(status, 'application/json', statusText),
        {
            ownedValue: {
                get: () => value,
                take: () => {
                    const result = value;
                    value = undefined;
                    return result;
                },
                clear: () => {
                    value = undefined;
                },
            },
        },
    );
}

export function safeResponseStatusText(value) {
    const text = String(value || '').trim();
    return /^[\x20-\x7E]*$/.test(text) ? text : '';
}

export function textResponse(text, status = 200, statusText) {
    const serialized = String(text);
    return createAbortablePayloadResponse(
        () => serialized,
        responseInit(status, 'text/plain; charset=utf-8', statusText),
    );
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
