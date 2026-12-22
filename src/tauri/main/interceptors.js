import { createAbortError, isAbortError } from './kernel/abort-error.js';
import { attachAbortSignalToResponse } from './http-utils.js';

export function createInterceptors({
    originalFetch,
    canHandleRequest,
    toUrl,
    routeRequest,
}) {
    const fetchPatchState = new WeakMap();
    const ajaxPatchState = new WeakMap();
    const OPAQUE_BASE_PROTOCOLS = new Set(['about:', 'blob:', 'data:', 'javascript:']);

    async function routedResponse(requestUrl, input, init, targetWindow) {
        const safeInit = init ?? {};
        const signal = safeInit.signal ?? input?.signal;
        if (!signal) return routeRequest(requestUrl, input, safeInit, targetWindow);
        if (signal.aborted) throw createAbortError();
        let onAbort;
        const aborted = new Promise((_, reject) => {
            onAbort = () => reject(createAbortError());
            signal.addEventListener('abort', onAbort, { once: true });
        });
        try {
            const pending = Promise.resolve(routeRequest(requestUrl, input, safeInit, targetWindow))
                .then((result) => {
                    if (signal?.aborted) {
                        // Opening may finish after the caller has already aborted.
                        void result.body?.cancel().catch(error => console.warn('Failed to close aborted response', error));
                        throw createAbortError();
                    }
                    return attachAbortSignalToResponse(result, signal);
                });
            return await Promise.race([pending, aborted]);
        } finally {
            signal.removeEventListener('abort', onAbort);
        }
    }

    function resolveWindowBaseUrl(targetWindow) {
        try {
            const href = String(targetWindow?.location?.href || '');
            if (href) {
                const parsedHref = new URL(href);
                if (!OPAQUE_BASE_PROTOCOLS.has(parsedHref.protocol)) {
                    return parsedHref.href;
                }
            }

            const origin = String(targetWindow?.location?.origin || '');
            if (origin && origin !== 'null') {
                return origin;
            }

        } catch {
            // Ignore cross-origin access failures.
        }

        return globalThis.location?.origin;
    }

    function patchFetch(targetWindow = window) {
        if (!targetWindow) {
            return;
        }

        let currentFetch;
        try {
            currentFetch = targetWindow.fetch;
        } catch {
            return;
        }

        const state = fetchPatchState.get(targetWindow);
        if (state && typeof currentFetch === 'function') {
            return;
        }

        const delegateFetch = (typeof currentFetch === 'function' ? currentFetch.bind(targetWindow) : null)
            ?? state?.delegateFetch
            ?? originalFetch;
        if (!delegateFetch) {
            return;
        }

        const patchedFetch = async function patchedFetch(input, init = {}) {
            const safeInit = init ?? {};
            const requestUrl = toUrl(input, resolveWindowBaseUrl(targetWindow));
            if (!requestUrl || !canHandleRequest(requestUrl, input, safeInit, targetWindow)) {
                return delegateFetch(...arguments);
            }

            return routedResponse(requestUrl, input, safeInit, targetWindow);
        };

        try {
            targetWindow.fetch = patchedFetch;
            fetchPatchState.set(targetWindow, { patchedFetch, delegateFetch });
        } catch {
            // Ignore non-writable or cross-origin fetch bindings.
        }
    }

    function patchJQueryAjax(targetWindow = window) {
        if (!targetWindow) {
            return;
        }

        let $;
        try {
            $ = targetWindow.jQuery || targetWindow.$;
        } catch {
            return;
        }
        if (!$ || typeof $.ajax !== 'function') {
            return;
        }

        const state = ajaxPatchState.get(targetWindow);
        if (state && state.owner === $ && typeof $.ajax === 'function') {
            return;
        }

        const originalAjax = $.ajax.bind($);

        const patchedAjax = function ajaxProxy(urlOrOptions, maybeOptions) {
            const isUrlArg = typeof urlOrOptions === 'string'
                || urlOrOptions instanceof URL
                || Object.prototype.toString.call(urlOrOptions) === '[object URL]';
            const options = isUrlArg
                ? { ...(maybeOptions || {}), url: urlOrOptions }
                : { ...(urlOrOptions || {}) };

            const requestUrl = toUrl(options.url, resolveWindowBaseUrl(targetWindow));
            if (!requestUrl || !canHandleRequest(requestUrl, options.url, {
                method: options.method || options.type || 'GET',
            }, targetWindow)) {
                return originalAjax(...arguments);
            }

            const method = String(options.method || options.type || 'GET').toUpperCase();
            const isBodylessMethod = method === 'GET' || method === 'HEAD';
            const isBinaryBody = (value) => {
                if (!value || typeof value !== 'object') return false;
                if (ArrayBuffer.isView(value)) return true;
                const tag = Object.prototype.toString.call(value);
                return tag === '[object FormData]'
                    || tag === '[object Blob]'
                    || tag === '[object File]'
                    || tag === '[object ArrayBuffer]';
            };
            const isUrlSearchParams = (value) => Object.prototype.toString.call(value) === '[object URLSearchParams]';
            const serializeParams = (value) => (typeof $.param === 'function'
                ? $.param(value)
                : new URLSearchParams(value).toString());

            if (isBodylessMethod && options.data != null) {
                const query = typeof options.data === 'string' ? options.data : serializeParams(options.data);
                if (query) {
                    requestUrl.search += (requestUrl.search ? '&' : '') + query;
                }
                options.data = undefined;
            } else if (!isBodylessMethod
                && options.data != null
                && options.processData !== false
                && typeof options.data === 'object'
                && !isBinaryBody(options.data)
                && !isUrlSearchParams(options.data)) {
                options.data = serializeParams(options.data);
            }
            const deferred = $.Deferred();
            const jqXHR = deferred.promise();
            const controller = new AbortController();
            const headers = new Headers(options.headers);
            if (typeof options.contentType === 'string' && options.contentType) {
                headers.set('Content-Type', options.contentType);
            } else if (options.contentType !== false
                && !isBodylessMethod
                && !headers.has('Content-Type')
                && !isBinaryBody(options.data)) {
                headers.set('Content-Type', 'application/x-www-form-urlencoded; charset=UTF-8');
            }
            const callbackContext = options.context ?? options;
            const onAbort = () => controller.abort();
            if (options.signal?.aborted) onAbort();
            else options.signal?.addEventListener('abort', onAbort, { once: true });

            let responseHeaders;
            jqXHR.readyState = 1;
            jqXHR.status = 0;
            jqXHR.abort = () => { controller.abort(); return jqXHR; };
            jqXHR.setRequestHeader = (key, value) => { headers.set(key, value); return jqXHR; };
            jqXHR.getResponseHeader = name => responseHeaders?.get(name) ?? null;
            jqXHR.getAllResponseHeaders = () => responseHeaders
                ? Array.from(responseHeaders, ([key, value]) => key + ': ' + value + '\r\n').join('') : null;
            deferred.done(options.success).fail(options.error);

            async function send() {
                if (options.beforeSend?.call(callbackContext, jqXHR, options) === false) onAbort();
                const init = { method, headers, body: options.data, signal: controller.signal };
                const response = await routedResponse(requestUrl, options.url, init, targetWindow);
                responseHeaders = response.headers;
                jqXHR.status = response.status;
                jqXHR.statusText = response.statusText;
                jqXHR.readyState = 2;
                const dataType = (options.dataType || '*').toLowerCase();
                const isJson = dataType === 'json' || (dataType === '*'
                    && /\bjson\b/i.test(response.headers.get('Content-Type') || ''));
                const noContent = response.status === 204 || method === 'HEAD';
                const text = jqXHR.responseText = await response.text();
                let payload = noContent ? undefined : text;
                if (isJson && !noContent) {
                    try {
                        payload = jqXHR.responseJSON = JSON.parse(text);
                    } catch (error) {
                        if (response.ok) throw error;
                    }
                }
                if (!response.ok) throw new Error(payload?.error || text || response.statusText);
                return payload;
            }

            send().then(payload => {
                jqXHR.readyState = 4;
                const status = jqXHR.status === 204 || method === 'HEAD' ? 'nocontent' : 'success';
                deferred.resolveWith(callbackContext, [payload, status, jqXHR]);
                options.complete?.call(callbackContext, jqXHR, status);
            }, error => {
                const status = isAbortError(error) ? 'abort' : error instanceof SyntaxError ? 'parsererror' : 'error';
                if (status === 'abort') jqXHR.status = 0;
                jqXHR.readyState = jqXHR.status ? 4 : 0;
                deferred.rejectWith(callbackContext, [jqXHR, status, error]);
                options.complete?.call(callbackContext, jqXHR, status);
            }).finally(() => options.signal?.removeEventListener('abort', onAbort));

            return jqXHR;
        };

        $.ajax = patchedAjax;
        if (targetWindow.$ && targetWindow.$ !== $) {
            targetWindow.$.ajax = patchedAjax;
        }
        if (targetWindow.jQuery && targetWindow.jQuery !== $) {
            targetWindow.jQuery.ajax = patchedAjax;
        }

        ajaxPatchState.set(targetWindow, { owner: $, patchedAjax });
    }

    return {
        patchFetch,
        patchJQueryAjax,
    };
}
