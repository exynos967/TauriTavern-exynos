// @ts-check

import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { decodeBase64ToBytes } from '../../../tauri/main/binary-utils.js';
import { commandErrorResponse } from '../../util/command-error-utils.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} InvokeFn
 */

/**
 * Complete set of native backend TTS actions handled by the `tts_handle` Tauri command.
 */
export const TTS_ACTIONS = Object.freeze([
    'azure/list',
    'azure/generate',
    'google/list-voices',
    'google/generate-voice',
    'google/list-native-voices',
    'google/generate-native-tts',
    'novelai/generate-voice',
    'openai/generate-voice',
    'openai/custom/generate-voice',
    'openai/electronhub/models',
    'openai/electronhub/generate-voice',
    'openai/chutes/generate-voice',
    'speech/elevenlabs/voices',
    'speech/elevenlabs/voice-settings',
    'speech/elevenlabs/synthesize',
    'speech/elevenlabs/history',
    'speech/elevenlabs/history-audio',
    'speech/elevenlabs/voices/add',
    'speech/pollinations/voices',
    'speech/pollinations/generate',
    'volcengine/generate-voice',
    'grok/voices',
    'grok/generate',
    'mimo/generate',
    'minimax/generate-voice',
]);

const TTS_ACTION_SET = new Set(TTS_ACTIONS);

/**
 * Fetch `Response` rejects non-ASCII `statusText` values, so strip invalid ones.
 * @param {unknown} value
 * @returns {string}
 */
function safeResponseStatusText(value) {
    const text = String(value || '').trim();
    return /^[\x20-\x7E]*$/.test(text) ? text : '';
}

/**
 * @param {unknown} action
 * @returns {string}
 */
function normalizeAction(action) {
    return String(action ?? '').trim().replace(/^\/+/, '');
}

/**
 * @param {string} text
 * @param {number} [status=200]
 * @param {string} [statusText='']
 * @returns {Response}
 */
function createTextResponse(text, status = 200, statusText = '') {
    /** @type {ResponseInit} */
    const init = {
        status,
        headers: {
            'Content-Type': 'text/plain; charset=utf-8',
        },
    };
    const safeStatusText = safeResponseStatusText(statusText);
    if (safeStatusText) {
        init.statusText = safeStatusText;
    }
    return new Response(String(text), init);
}

/**
 * @param {unknown} value
 * @returns {{ status: number, contentType: string, bodyBase64: string, statusText: string }}
 */
function normalizeTtsPayload(value) {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
        return {
            status: 500,
            contentType: 'text/plain; charset=utf-8',
            bodyBase64: '',
            statusText: 'Invalid response',
        };
    }

    const record = /** @type {Record<string, any>} */ (value);
    const status = Number(record.status);
    const safeStatus = Number.isFinite(status) && status >= 100 && status <= 599 ? status : 500;
    const contentType = String(record.contentType || record.content_type || 'application/octet-stream').trim()
        || 'application/octet-stream';
    const bodyBase64 = String(record.bodyBase64 || record.body_base64 || '');
    const statusText = safeResponseStatusText(record.statusText || record.status_text);

    return {
        status: safeStatus,
        contentType,
        bodyBase64,
        statusText,
    };
}

/**
 * @param {unknown} payload
 * @returns {Response}
 */
function createTtsResponse(payload) {
    const response = normalizeTtsPayload(payload);
    /** @type {ResponseInit} */
    const init = {
        status: response.status,
        headers: {
            'Content-Type': response.contentType,
        },
    };
    if (response.statusText) {
        init.statusText = response.statusText;
    }
    return new Response(decodeBase64ToBytes(response.bodyBase64), init);
}

/**
 * Invokes a native TTS action via `tts_handle` and decodes its base64 payload
 * into a standard `Response` (preserving binary audio, JSON, and error bodies).
 *
 * @param {string} action
 * @param {any} [body={}]
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<Response>}
 */
export async function invokeTtsAction(action, body = {}, invokeFn = hostInvoke) {
    const path = normalizeAction(action);
    if (!TTS_ACTION_SET.has(path)) {
        const message = `Not found: Unsupported TTS route: ${path}`;
        return createTextResponse(message, 404, message);
    }

    try {
        const payload = await invokeFn('tts_handle', {
            path,
            body: body || {},
            locale: getSillyTavernLocale(),
        });
        return createTtsResponse(payload);
    } catch (error) {
        const resolved = commandErrorResponse(error);
        return createTextResponse(resolved.body, resolved.status, resolved.body);
    }
}

/**
 * Fetches the raw ElectronHub model catalog response through `tts_handle`.
 *
 * @param {Record<string, any>} [body={}]
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<Response>}
 */
export function fetchElectronHubModelsResponse(body = {}, invokeFn = hostInvoke) {
    return invokeTtsAction('openai/electronhub/models', body, invokeFn);
}
