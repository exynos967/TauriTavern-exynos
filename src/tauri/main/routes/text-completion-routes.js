// @ts-check

import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';
import { copyGenerationPayload } from '../services/ai/generation-sessions.js';
import { registerPostShims } from './route-helpers.js';

/** @param {string} text */
const buildErrorChunk = text => ({ choices: [{ index: 0, text }] });

/** @param {string} text */
const buildErrorCompletion = text => ({ choices: [{ index: 0, text, finish_reason: 'stop' }] });

/** @param {string} text */
const buildHordeErrorStatus = text => ({ done: true, generations: [{ text }] });

/** @param {string} data @returns {string} */
function extractChunkText(data) {
    const parsed = JSON.parse(data);
    const text = parsed?.choices?.[0]?.text ?? parsed?.content;
    return typeof text === 'string' ? text : '';
}

/** @param {string} data @returns {string} */
function extractHordeText(data) {
    const text = JSON.parse(data)?.generations?.[0]?.text;
    return typeof text === 'string' ? text : '';
}

/** @param {unknown} body @returns {boolean} */
const isForced = body => Boolean(/** @type {{ force?: unknown } | null} */ (body)?.force);

/**
 * Upstream's `/api/backends/text-completions/*` and `/api/horde/*` + `/api/backends/koboldhorde/generate`.
 * Status and props failures are not JSON, so the page reports no connection; generation failures follow
 * the chat completion routes.
 *
 * @param {any} router
 * @param {{ safeInvoke: (command: import('../context/types.js').TauriInvokeCommand, args?: any) => Promise<any> }} context
 * @param {{ jsonResponse: (data: unknown, status?: number) => Response; textResponse?: (text: string, status?: number) => Response }} responses
 * @param {ReturnType<import('../services/ai/generation-sessions.js').createGenerationSessions>} generation
 */
export function registerTextCompletionRoutes(router, context, responses, generation) {
    const { jsonResponse } = responses;
    const withLocale = (/** @type {{ body: unknown }} */ { body }) => ({ dto: body, locale: getSillyTavernLocale() });

    router.post('/api/backends/text-completions/status', async (/** @type {{ body: unknown }} */ { body }) => {
        const status = await context.safeInvoke('get_text_completions_status', withLocale({ body }));
        const response = jsonResponse({ result: status.result, data: status.data });
        if (status.supports_tokenization) {
            response.headers.set('x-supports-tokenization', 'true');
        }
        return response;
    });

    registerPostShims(router, context, responses, [
        { path: '/api/backends/text-completions/props', command: 'get_text_completions_props', args: withLocale },
        { path: '/api/backends/text-completions/ollama/download', command: 'download_ollama_model', args: withLocale, ok: true },
        { path: '/api/backends/text-completions/tabby/download', command: 'download_tabby_model', args: withLocale, ok: true },
        { path: '/api/horde/status', command: 'horde_handle', args: () => ({ request: { action: 'check_status' } }), ok: true },
        { path: '/api/horde/text-workers', command: 'horde_handle', args: (/** @type {{ body: unknown }} */ { body }) => ({ request: { action: 'get_text_workers', force: isForced(body) } }) },
        { path: '/api/horde/text-models', command: 'horde_handle', args: (/** @type {{ body: unknown }} */ { body }) => ({ request: { action: 'get_text_models', force: isForced(body) } }) },
        { path: '/api/horde/user-info', command: 'horde_handle', args: () => ({ request: { action: 'get_user_info' } }) },
    ]);

    router.post('/api/backends/text-completions/generate', (
        /** @type {{ body: unknown; init?: RequestInit }} */ { body, init },
    ) => {
        const payload = copyGenerationPayload(body);
        const args = { dto: payload, locale: getSillyTavernLocale() };

        return generation.generate({
            payload,
            signal: init?.signal,
            chunkText: extractChunkText,
            startStream: (streamId) => context.safeInvoke('start_text_completion_stream', { ...args, streamId }),
            errorChunk: buildErrorChunk,
            nonStream: {
                run: () => generation.request({ command: 'generate_text_completion', args, signal: init?.signal }),
                errorCompletion: buildErrorCompletion,
                quietErrorResponse: (error, errorMessage) => jsonResponse({
                    error: true,
                    status: commandErrorResponse(error).status,
                    response: errorMessage,
                }),
            },
            label: 'Text completion',
        });
    });

    router.post('/api/backends/koboldhorde/generate', (
        /** @type {{ body: unknown; init?: RequestInit }} */ { body, init },
    ) => {
        const payload = copyGenerationPayload(body);

        return generation.generate({
            payload,
            signal: init?.signal,
            chunkText: extractHordeText,
            startStream: (streamId) => context.safeInvoke('horde_handle', {
                request: { action: 'start_text_stream', streamId, dto: payload },
            }),
            errorChunk: buildHordeErrorStatus,
            label: 'Horde',
        });
    });
}
