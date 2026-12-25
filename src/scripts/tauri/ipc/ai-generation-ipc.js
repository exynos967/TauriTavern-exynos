// @ts-check

import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { getActiveHostContext } from '../../../tauri/main/context/runtime-context.js';
import { createAbortError } from '../../../tauri/main/kernel/abort-error.js';
import {
    getUpstreamFailureDetails,
    getUserFacingErrorMessage,
} from '../../../tauri/main/services/ai/ai-error-presenter.js';
import { createChatCompletionDto } from '../../../tauri/main/services/ai/chat-completion-dto.js';
import {
    copyGenerationPayload,
    createGenerationSessions,
    isRequestCancelled,
} from '../../../tauri/main/services/ai/generation-sessions.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * @typedef {import('../../../tauri/main/context/types.js').TauriInvokeCommand} TauriInvokeCommand
 * @typedef {import('../../../tauri/main/context/types.js').TauriMainContext} TauriMainContext
 * @typedef {(command: TauriInvokeCommand, args?: any, options?: any) => Promise<any>} AiInvokeFn
 * @typedef {ReturnType<typeof createGenerationSessions>} GenerationSessions
 * @typedef {{
 *   context?: Pick<TauriMainContext, 'safeInvoke'> | null | undefined;
 *   safeInvoke?: AiInvokeFn | undefined;
 *   invoke?: AiInvokeFn | undefined;
 *   generation?: GenerationSessions | undefined;
 *   getLocale?: (() => string) | undefined;
 * }} AiGenerationIpcDeps
 * @typedef {{
 *   signal?: AbortSignal | null | undefined;
 *   fetchRewrite?: TauriTavernFetchRewriteTrace | undefined;
 * }} AiGenerationRequestOptions
 */

/** @type {WeakMap<object, GenerationSessions>} */
const sessionsByContext = new WeakMap();

/** @type {WeakMap<Function, GenerationSessions>} */
const sessionsByInvoke = new WeakMap();

/**
 * @param {unknown} value
 * @returns {string}
 */
function safeStatusText(value) {
    const text = String(value ?? '').trim();
    return /^[\x20-\x7E]*$/.test(text) ? text : '';
}

/**
 * @param {unknown} data
 * @param {number} [status]
 * @param {string} [statusText]
 * @returns {Response}
 */
function jsonResponse(data, status = 200, statusText = '') {
    /** @type {ResponseInit} */
    const init = {
        status,
        headers: { 'Content-Type': 'application/json' },
    };
    const safe = safeStatusText(statusText);
    if (safe) {
        init.statusText = safe;
    }
    return new Response(JSON.stringify(data), init);
}

/**
 * Races an async command against an optional AbortSignal without leaking unhandled rejections.
 * @template T
 * @param {Promise<T>} promise
 * @param {AbortSignal | null | undefined} signal
 * @returns {Promise<T>}
 */
async function withAbortSignal(promise, signal) {
    if (!signal) {
        return promise;
    }
    if (signal.aborted) {
        void promise.catch(() => {});
        throw createAbortError();
    }

    let aborted = false;
    /** @type {(() => void) | null} */
    let onAbort = null;
    const abortPromise = new Promise((_, reject) => {
        onAbort = () => {
            aborted = true;
            reject(createAbortError());
        };
        signal.addEventListener('abort', onAbort, { once: true });
    });

    const guardedPromise = promise.catch((error) => {
        if (aborted) {
            return /** @type {any} */ (undefined);
        }
        throw error;
    });

    try {
        const result = await Promise.race([guardedPromise, abortPromise]);
        if (signal.aborted) {
            throw createAbortError();
        }
        return result;
    } finally {
        if (onAbort) {
            signal.removeEventListener('abort', onAbort);
        }
    }
}

/**
 * @param {AiGenerationIpcDeps} [deps]
 * @param {{ isolateGeneration?: boolean }} [options]
 * @returns {{
 *   safeInvoke: AiInvokeFn;
 *   generation: GenerationSessions;
 *   getLocale: () => string;
 * }}
 */
function resolveAiRuntime(deps = {}, options = {}) {
    const getLocale = deps.getLocale ?? getSillyTavernLocale;
    const activeContext = deps.context !== undefined ? deps.context : getActiveHostContext();
    const explicitInvoke = deps.safeInvoke ?? deps.invoke;

    if (explicitInvoke) {
        if (deps.generation) {
            return { safeInvoke: explicitInvoke, generation: deps.generation, getLocale };
        }
        if (options.isolateGeneration) {
            return {
                safeInvoke: explicitInvoke,
                generation: createGenerationSessions({ safeInvoke: explicitInvoke }),
                getLocale,
            };
        }
        let generation = sessionsByInvoke.get(explicitInvoke);
        if (!generation) {
            generation = createGenerationSessions({ safeInvoke: explicitInvoke });
            sessionsByInvoke.set(explicitInvoke, generation);
        }
        return { safeInvoke: explicitInvoke, generation, getLocale };
    }

    if (activeContext) {
        const safeInvoke = activeContext.safeInvoke;
        if (deps.generation) {
            return { safeInvoke, generation: deps.generation, getLocale };
        }
        if (options.isolateGeneration) {
            return {
                safeInvoke,
                generation: createGenerationSessions(activeContext),
                getLocale,
            };
        }
        let generation = sessionsByContext.get(activeContext);
        if (!generation) {
            generation = createGenerationSessions(activeContext);
            sessionsByContext.set(activeContext, generation);
        }
        return { safeInvoke, generation, getLocale };
    }

    /** @type {AiInvokeFn} */
    const fallbackInvoke = hostInvoke;
    if (deps.generation) {
        return { safeInvoke: fallbackInvoke, generation: deps.generation, getLocale };
    }
    if (options.isolateGeneration) {
        return {
            safeInvoke: fallbackInvoke,
            generation: createGenerationSessions({ safeInvoke: fallbackInvoke }),
            getLocale,
        };
    }
    let generation = sessionsByInvoke.get(fallbackInvoke);
    if (!generation) {
        generation = createGenerationSessions({ safeInvoke: fallbackInvoke });
        sessionsByInvoke.set(fallbackInvoke, generation);
    }
    return { safeInvoke: fallbackInvoke, generation, getLocale };
}

/**
 * @param {string} data
 * @returns {string}
 */
function extractChatChunkText(data) {
    const parsed = JSON.parse(data);
    const delta = parsed?.choices?.[0]?.delta;
    return typeof delta?.content === 'string' ? delta.content : '';
}

/**
 * @param {{
 *   safeInvoke: AiInvokeFn;
 *   generation: GenerationSessions;
 *   getLocale: () => string;
 * }} runtime
 */
function createBoundAiGenerationIpc(runtime) {
    const { safeInvoke, generation, getLocale } = runtime;

    /**
     * Executes a raw non-stream chat completion request through the shared generation session.
     * Used by chat-completion non-stream generation and multimodal image captioning.
     * @param {unknown} payload
     * @param {AiGenerationRequestOptions} [options]
     * @returns {Promise<any>}
     */
    async function requestChatCompletion(payload, options = {}) {
        const normalizedPayload = copyGenerationPayload(payload);
        return generation.request({
            command: 'generate_chat_completion',
            args: {
                dto: await createChatCompletionDto(normalizedPayload),
                locale: getLocale(),
            },
            signal: options?.signal,
        });
    }

    /**
     * Checks chat-completion backend status and model availability.
     * Preserves HTTP 200 structured error/cancellation payloads expected by `openai.js`.
     * @param {unknown} payload
     * @param {AiGenerationRequestOptions} [options]
     * @returns {Promise<Response>}
     */
    async function checkChatCompletionStatus(payload, options = {}) {
        const signal = options?.signal;
        if (signal?.aborted) {
            throw createAbortError();
        }

        try {
            const result = await withAbortSignal(
                safeInvoke('get_chat_completions_status', {
                    dto: payload,
                    locale: getLocale(),
                }),
                signal,
            );
            return jsonResponse(result);
        } catch (error) {
            if (signal?.aborted) {
                throw createAbortError();
            }
            if (isRequestCancelled(error)) {
                return jsonResponse({ cancelled: true, data: [] });
            }
            console.error('Chat completion status failed:', error);
            const details = getUpstreamFailureDetails(error);
            return jsonResponse(
                {
                    error: true,
                    message: getUserFacingErrorMessage(error),
                    ...(details ? {
                        code: details.code,
                        category: details.category,
                        message_key: details.messageKey,
                        ...(details.endpoint ? { endpoint: details.endpoint } : {}),
                    } : {}),
                    data: { data: [] },
                },
                200,
            );
        }
    }

    /**
     * Runs a streaming or non-streaming chat completion via direct Tauri IPC,
     * returning a standard Web `Response` (SSE stream or JSON completion).
     * @param {unknown} payload
     * @param {AiGenerationRequestOptions} [options]
     * @returns {Promise<Response>}
     */
    function generateChatCompletion(payload, options = {}) {
        const normalizedPayload = copyGenerationPayload(payload);
        delete normalizedPayload._tauritavern_fetch_rewrite;
        if (options?.fetchRewrite) {
            normalizedPayload._tauritavern_fetch_rewrite = options.fetchRewrite;
        }

        return generation.generate({
            payload: normalizedPayload,
            signal: options?.signal,
            chunkText: extractChatChunkText,
            startStream: async (streamId) => safeInvoke('start_chat_completion_stream', {
                streamId,
                dto: await createChatCompletionDto(normalizedPayload),
                locale: getLocale(),
            }),
            nonStream: {
                run: () => requestChatCompletion(normalizedPayload, options),
            },
            label: 'Chat completion',
        });
    }

    return {
        requestChatCompletion,
        checkChatCompletionStatus,
        generateChatCompletion,
    };
}

/**
 * Creates an isolated AI generation IPC client with its own generation session tracker.
 * Intended for isolated unit tests and custom dependency injection.
 * @param {AiGenerationIpcDeps} [deps]
 */
export function createAiGenerationIpc(deps = {}) {
    return createBoundAiGenerationIpc(resolveAiRuntime(deps, { isolateGeneration: true }));
}

/**
 * @param {unknown} payload
 * @param {AiGenerationRequestOptions} [options]
 * @param {AiGenerationIpcDeps} [deps]
 * @returns {Promise<any>}
 */
export function requestChatCompletion(payload, options = {}, deps = {}) {
    return createBoundAiGenerationIpc(resolveAiRuntime(deps)).requestChatCompletion(payload, options);
}

/**
 * @param {unknown} payload
 * @param {AiGenerationRequestOptions} [options]
 * @param {AiGenerationIpcDeps} [deps]
 * @returns {Promise<Response>}
 */
export function checkChatCompletionStatus(payload, options = {}, deps = {}) {
    return createBoundAiGenerationIpc(resolveAiRuntime(deps)).checkChatCompletionStatus(payload, options);
}

/**
 * @param {unknown} payload
 * @param {AiGenerationRequestOptions} [options]
 * @param {AiGenerationIpcDeps} [deps]
 * @returns {Promise<Response>}
 */
export function generateChatCompletion(payload, options = {}, deps = {}) {
    return createBoundAiGenerationIpc(resolveAiRuntime(deps)).generateChatCompletion(payload, options);
}
