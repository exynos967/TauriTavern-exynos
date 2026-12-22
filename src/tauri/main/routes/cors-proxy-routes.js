import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { streamResponse, textResponse, toRequest } from '../http-utils.js';
import { createAbortError } from '../kernel/abort-error.js';
import { encodeIpcByteBody } from '../services/files/ipc-byte-body.js';
import { createByteStreamService } from '../services/files/byte-stream-service.js';

const REQUEST_HEADER = 'cors-proxy-request';
let fallbackRequestSeq = 0;

function abortErrorForSignal(signal) {
    return signal?.reason !== undefined ? signal.reason : createAbortError();
}

function nextRequestId() {
    if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
        return crypto.randomUUID();
    }
    fallbackRequestSeq += 1;
    return `cors-proxy-${Date.now()}-${fallbackRequestSeq}`;
}

function raceWithAbort(promise, signal) {
    if (!signal) return promise;
    if (signal.aborted) {
        void promise.catch(() => {});
        return Promise.reject(abortErrorForSignal(signal));
    }
    return new Promise((resolve, reject) => {
        const onAbort = () => reject(abortErrorForSignal(signal));
        signal.addEventListener('abort', onAbort, { once: true });
        promise.then(
            (value) => {
                signal.removeEventListener('abort', onAbort);
                resolve(value);
            },
            (error) => {
                signal.removeEventListener('abort', onAbort);
                reject(error);
            },
        );
    });
}

/**
 * Upstream's `/proxy/<url>`: the host sends the page's request to `<url>` and returns the response as received.
 * Both `'/proxy/' + url` and `'/proxy/' + encodeURIComponent(url)` name the same target.
 */
export function registerCorsProxyRoutes(router, context) {
    const { createByteStream } = createByteStreamService({
        invoke: (...args) => context.invokeTransport(...args),
    });

    router.all('/proxy/*', async ({ url, wildcard, input, init }) => {
        let target;
        try {
            // A raw target may itself contain escaped path separators.
            target = (/^https?:\/\//i.test(wildcard) ? wildcard : decodeURIComponent(wildcard)) + url.search;
        } catch {
            return textResponse(`Bad request: invalid proxy target: ${wildcard}`, 400);
        }

        const signal = init?.signal ?? (input instanceof Request ? input.signal : undefined);
        if (signal?.aborted) {
            throw abortErrorForSignal(signal);
        }

        const request = toRequest(url, input, init);
        const bodyBuffer = await raceWithAbort(request.arrayBuffer(), signal);
        if (signal?.aborted) {
            throw abortErrorForSignal(signal);
        }

        const { body, headers } = encodeIpcByteBody(new Uint8Array(bodyBuffer));
        const requestId = nextRequestId();
        const metadata = {
            method: request.method,
            url: target,
            headers: [...request.headers],
            locale: getSillyTavernLocale(),
            requestId,
        };

        const invokePromise = context.invokeTransport('send_cors_proxy_request', body, {
            headers: { ...headers, [REQUEST_HEADER]: encodeURIComponent(JSON.stringify(metadata)) },
        });

        let response;
        if (!signal) {
            response = await invokePromise;
        } else {
            response = await new Promise((resolve, reject) => {
                let settled = false;
                const onAbort = () => {
                    if (settled) return;
                    settled = true;
                    const abortErr = abortErrorForSignal(signal);
                    void Promise.resolve(
                        context.invokeTransport('cancel_cors_proxy_request', { requestId }),
                    ).catch(() => {});
                    void invokePromise.then(
                        (lateRes) => {
                            if (lateRes && lateRes.rid !== null && lateRes.rid !== undefined) {
                                return createByteStream(lateRes.rid).cancel(abortErr);
                            }
                        },
                        () => {},
                    ).catch(() => {});
                    reject(abortErr);
                };
                if (signal.aborted) {
                    onAbort();
                    return;
                }
                signal.addEventListener('abort', onAbort, { once: true });
                invokePromise.then(
                    (res) => {
                        if (settled) return;
                        settled = true;
                        signal.removeEventListener('abort', onAbort);
                        resolve(res);
                    },
                    (error) => {
                        if (settled) return;
                        settled = true;
                        signal.removeEventListener('abort', onAbort);
                        reject(error);
                    },
                );
            });
        }

        if (signal?.aborted) {
            const abortErr = abortErrorForSignal(signal);
            if (response.rid !== null && response.rid !== undefined) {
                await createByteStream(response.rid).cancel(abortErr).catch(() => {});
            }
            throw abortErr;
        }

        const responseInit = {
            status: response.status,
            statusText: response.statusText,
            headers: response.headers,
        };
        if (response.rid === null || response.rid === undefined) {
            return new Response(null, responseInit);
        }
        const byteStream = createByteStream(response.rid);
        return streamResponse(byteStream, responseInit, signal);
    }, { body: 'none' });
}
