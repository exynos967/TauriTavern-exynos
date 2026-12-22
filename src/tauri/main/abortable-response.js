import { createAbortError } from './kernel/abort-error.js';

const STREAM_BOUND_SIGNAL = Symbol('tt.streamBoundSignal');
const BODY_READ_METHODS = ['arrayBuffer', 'blob', 'bytes', 'formData', 'json', 'text'];

/** @param {AbortSignal | null | undefined} signal */
function abortErrorForSignal(signal) {
    return signal?.reason !== undefined ? signal.reason : createAbortError();
}

/**
 * Snapshots a Response's current status and headers so clones inherit headers mutated after
 * construction while keeping independent Headers instances.
 *
 * @param {Response} response
 * @returns {ResponseInit}
 */
function snapshotResponseInit(response) {
    /** @type {ResponseInit} */
    const init = {
        status: response.status,
        headers: new Headers(response.headers),
    };
    if (response.statusText) {
        init.statusText = response.statusText;
    }
    return init;
}

/**
 * Attaches an AbortSignal to a Response so body streams, clones, and convenience readers
 * consistently reject on abort.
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
    /** @type {(value: unknown) => void} */
    let resolveFailure;
    const failure = new Promise((resolve) => {
        resolveFailure = resolve;
    });

    /**
     * @param {ReadableStream<Uint8Array>} branchSource
     * @param {ResponseInit} branchInit
     * @returns {Response}
     */
    const buildStreamBranch = (branchSource, branchInit) => {
        let teeSource = branchSource;
        const body = signal
            ? abortGatedBranchStream(() => teeSource, signal, failure)
            : branchSource;
        const response = new Response(body, branchInit);
        if (signal) {
            response[STREAM_BOUND_SIGNAL] = signal;
            const nativeClone = Response.prototype.clone;
            response.clone = () => {
                if (response.bodyUsed || response.body?.locked) {
                    return nativeClone.call(response);
                }
                const [left, right] = teeSource.tee();
                teeSource = left;
                return buildStreamBranch(right, snapshotResponseInit(response));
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

    let response;
    try {
        response = buildStreamBranch(readable, init);
    } catch (error) {
        resolveFailure(error);
        void stream.cancel(error).catch(() => {});
        throw error;
    }

    stream.pipeTo(writable, { signal }).then(
        () => resolveFailure(null),
        (error) => resolveFailure(error),
    );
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
