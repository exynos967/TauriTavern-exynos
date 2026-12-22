// @ts-check

import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { getActiveHostContext } from '../../../tauri/main/context/runtime-context.js';
import { createAbortError } from '../../../tauri/main/kernel/abort-error.js';
import { buildLegacyErrorPayload } from '../../../tauri/main/services/ai/ai-error-presenter.js';
import { isRequestCancelled } from '../../../tauri/main/services/ai/generation-sessions.js';
import { modelAcceptsImages } from '../../util/model-image-input.js';
import { hostInvoke } from '../host-invoke.js';
import { requestChatCompletion } from './ai-generation-ipc.js';

/**
 * @typedef {import('../../../tauri/main/context/types.js').TauriInvokeCommand} TauriInvokeCommand
 * @typedef {import('../../../tauri/main/context/types.js').TauriMainContext} TauriMainContext
 * @typedef {(command: TauriInvokeCommand, args?: any, options?: any) => Promise<any>} CaptionInvokeFn
 * @typedef {{
 *   signal?: AbortSignal | null | undefined;
 * }} CaptionRequestOptions
 * @typedef {{
 *   context?: Pick<TauriMainContext, 'safeInvoke'> | null | undefined;
 *   safeInvoke?: CaptionInvokeFn | undefined;
 *   invoke?: CaptionInvokeFn | undefined;
 *   invokeChatCompletion?: ((dto: Record<string, unknown>, signal?: AbortSignal | null | undefined) => Promise<any>) | undefined;
 *   listModels?: ((dto: Record<string, unknown>) => Promise<any>) | undefined;
 *   getLocale?: (() => string) | undefined;
 * }} CaptionIpcDeps
 */

export const CAPTION_UNAVAILABLE_MESSAGE = 'Image captioning is not implemented in the TauriTavern native backend.';

const UNAVAILABLE_CAPTION_PROVIDERS = new Set([
    'extra',
    'extras',
    'horde',
    'ollama',
]);

/** @type {Readonly<Record<string, string>>} */
export const CAPTION_SOURCES = Object.freeze({
    openai: 'openai',
    openrouter: 'openrouter',
    custom: 'custom',
    anthropic: 'claude',
    google: 'makersuite',
    vertexai: 'vertexai',
    cohere: 'cohere',
    groq: 'groq',
    mistral: 'mistralai',
    xai: 'xai',
    moonshot: 'moonshot',
    nanogpt: 'nanogpt',
    chutes: 'chutes',
    electronhub: 'electronhub',
    pollinations: 'pollinations',
    workers_ai: 'workers_ai',
    zai: 'zai',
});

/** @type {Readonly<Record<string, string>>} */
export const MULTIMODAL_MODEL_PROVIDERS = Object.freeze({
    openrouter: 'openrouter',
    chutes: 'chutes',
    electronhub: 'electronhub',
    mistral: 'mistralai',
    moonshot: 'moonshot',
    nanogpt: 'nanogpt',
    pollinations: 'pollinations',
    workers_ai: 'workers_ai',
    xai: 'xai',
});

export class CaptionRequestError extends Error {
    /**
     * @param {number} status
     * @param {string} message
     * @param {{ payload?: Record<string, unknown>; cause?: unknown }} [options]
     */
    constructor(status, message, options = {}) {
        super(message, options.cause === undefined ? undefined : { cause: options.cause });
        this.name = 'CaptionRequestError';
        this.status = status;
        /** @type {Record<string, unknown> | undefined} */
        this.payload = options.payload;
    }
}

/**
 * @param {unknown} value
 * @returns {Record<string, unknown>}
 */
function asObject(value) {
    return value && typeof value === 'object' && !Array.isArray(value)
        ? /** @type {Record<string, unknown>} */ (value)
        : {};
}

/**
 * @param {Record<string, unknown>} payload
 * @param {string} key
 * @returns {string}
 */
function requiredString(payload, key) {
    const value = payload[key];
    if (typeof value !== 'string' || !value.trim()) {
        throw new CaptionRequestError(400, `Image captioning request requires a non-empty ${key}.`);
    }
    return value.trim();
}

/**
 * @param {Record<string, unknown>} payload
 * @param {string} key
 * @returns {string}
 */
function optionalString(payload, key) {
    const value = payload[key];
    if (value === undefined || value === null) {
        return '';
    }
    if (typeof value !== 'string') {
        throw new CaptionRequestError(400, `Image captioning request field must be a string: ${key}.`);
    }
    return value.trim();
}

/**
 * @param {string} api
 * @returns {'anthropic' | 'google' | 'openai'}
 */
function captionGroupFor(api) {
    if (api === 'anthropic') {
        return 'anthropic';
    }
    if (api === 'google' || api === 'vertexai') {
        return 'google';
    }
    return 'openai';
}

/**
 * @param {string} image
 * @returns {'image' | 'video'}
 */
function parseMedia(image) {
    const separator = image.indexOf(',');
    const header = separator >= 0 ? image.slice(0, separator) : '';
    const match = /^data:(image|video)\/[^;,]+;base64$/i.exec(header);
    if (!match || !match[1] || !image.slice(separator + 1).trim()) {
        throw new CaptionRequestError(400, 'Image captioning requires a base64 image or video data URL.');
    }
    return /** @type {'image' | 'video'} */ (match[1].toLowerCase());
}

/**
 * @param {string} provider
 * @param {unknown} body
 * @returns {Record<string, unknown>}
 */
function buildCaptionPayload(provider, body) {
    const normalizedProvider = String(provider || '').trim().toLowerCase();
    if (UNAVAILABLE_CAPTION_PROVIDERS.has(normalizedProvider)) {
        throw new CaptionRequestError(501, CAPTION_UNAVAILABLE_MESSAGE);
    }

    const payload = asObject(body);
    const api = optionalString(payload, 'api').toLowerCase() || normalizedProvider;
    if (UNAVAILABLE_CAPTION_PROVIDERS.has(api)) {
        throw new CaptionRequestError(501, CAPTION_UNAVAILABLE_MESSAGE);
    }

    const source = Object.prototype.hasOwnProperty.call(CAPTION_SOURCES, api)
        ? CAPTION_SOURCES[api]
        : '';
    if (!source) {
        throw new CaptionRequestError(501, `Image captioning via "${api}" is not implemented in the TauriTavern native backend.`);
    }

    if (normalizedProvider && normalizedProvider !== api && captionGroupFor(api) !== normalizedProvider) {
        throw new CaptionRequestError(400, `Image captioning API "${api}" does not match this endpoint.`);
    }

    const image = requiredString(payload, 'image');
    const model = requiredString(payload, 'model');
    const prompt = payload.prompt;
    if (typeof prompt !== 'string') {
        throw new CaptionRequestError(400, 'Image captioning request field must be a string: prompt.');
    }

    const mediaKind = parseMedia(image);
    if (mediaKind === 'video' && !['google', 'vertexai', 'zai'].includes(api)) {
        throw new CaptionRequestError(400, `Image captioning via "${api}" does not support video input.`);
    }

    const media = mediaKind === 'video'
        ? { type: 'video_url', video_url: { url: image } }
        : { type: 'image_url', image_url: { url: image } };
    const text = { type: 'text', text: prompt };
    /** @type {Record<string, unknown>} */
    const dto = {
        chat_completion_source: source,
        model,
        type: 'quiet',
        stream: false,
        messages: [{
            role: 'user',
            content: api === 'anthropic' ? [media, text] : [text, media],
        }],
        reverse_proxy: optionalString(payload, 'reverse_proxy'),
        proxy_password: optionalString(payload, 'proxy_password'),
    };

    if (api === 'custom') {
        dto.custom_url = requiredString(payload, 'server_url');
        dto.custom_api_format = 'openai_compat';
        dto.custom_include_headers = payload.custom_include_headers ?? null;
        dto.custom_include_body = payload.custom_include_body ?? null;
        dto.custom_exclude_body = payload.custom_exclude_body ?? null;
    } else if (api === 'vertexai') {
        dto.vertexai_auth_mode = optionalString(payload, 'vertexai_auth_mode');
        dto.vertexai_region = optionalString(payload, 'vertexai_region');
        dto.vertexai_express_project_id = optionalString(payload, 'vertexai_express_project_id');
    } else if (api === 'zai') {
        dto.zai_endpoint = optionalString(payload, 'zai_endpoint');
        dto.max_tokens = 4096;
    } else if (api === 'workers_ai') {
        dto.workers_ai_account_id = optionalString(payload, 'workers_ai_account_id');
    } else if (api === 'moonshot') {
        dto.moonshot_endpoint = optionalString(payload, 'moonshot_endpoint');
    } else if (api === 'pollinations') {
        dto.pollinations_endpoint = optionalString(payload, 'pollinations_endpoint');
    } else if (api === 'anthropic') {
        dto.max_tokens = 4096;
    }

    return dto;
}

/**
 * @param {any} completion
 * @returns {string}
 */
function captionFromCompletion(completion) {
    const caption = completion?.choices?.[0]?.message?.content;
    if (typeof caption !== 'string' || !caption.trim()) {
        throw new Error('Image captioning response is missing assistant text.');
    }
    return caption.trim();
}

/**
 * @param {CaptionIpcDeps} [deps]
 * @returns {{
 *   invokeChatCompletion: (dto: Record<string, unknown>, signal?: AbortSignal | null | undefined) => Promise<any>;
 *   listModels: (dto: Record<string, unknown>) => Promise<any>;
 * }}
 */
function resolveCaptionDeps(deps = {}) {
    const getLocale = deps.getLocale ?? getSillyTavernLocale;
    const activeContext = deps.context !== undefined ? deps.context : getActiveHostContext();
    /** @type {CaptionInvokeFn} */
    const safeInvoke = deps.safeInvoke ?? deps.invoke ?? activeContext?.safeInvoke ?? hostInvoke;

    const invokeChatCompletion = deps.invokeChatCompletion
        ?? ((dto, signal) => requestChatCompletion(dto, { signal }, {
            context: deps.context,
            safeInvoke: deps.safeInvoke,
            invoke: deps.invoke,
            getLocale,
        }));

    const listModels = deps.listModels
        ?? ((dto) => safeInvoke('get_chat_completions_status', {
            dto,
            locale: getLocale(),
        }));

    return { invokeChatCompletion, listModels };
}

/**
 * Generates a caption for an image or supported video via native multimodal chat completion.
 * @param {string} provider Provider name (e.g. `'openai'`, `'google'`, `'anthropic'`, `'vertexai'`, `'ollama'`)
 * @param {unknown} payload Request payload (`image`, `prompt`, `model`, provider options)
 * @param {CaptionRequestOptions} [options]
 * @param {CaptionIpcDeps} [deps]
 * @returns {Promise<{ caption: string }>}
 */
export async function captionImage(provider, payload, options = {}, deps = {}) {
    const { invokeChatCompletion } = resolveCaptionDeps(deps);
    try {
        const dto = buildCaptionPayload(provider, payload);
        const completion = await invokeChatCompletion(dto, options?.signal);
        return { caption: captionFromCompletion(completion) };
    } catch (error) {
        if (error instanceof CaptionRequestError) {
            throw error;
        }
        if (isRequestCancelled(error)) {
            throw createAbortError();
        }
        console.error('Image captioning failed:', error);
        const legacyPayload = buildLegacyErrorPayload(error);
        const message = typeof legacyPayload.error.message === 'string' && legacyPayload.error.message.trim()
            ? legacyPayload.error.message
            : 'Image captioning failed.';
        throw new CaptionRequestError(502, message, {
            payload: legacyPayload,
            cause: error,
        });
    }
}

/**
 * Lists multimodal (vision-capable) model IDs for a supported chat-completion provider.
 * Throws a 404 `CaptionRequestError` for unsupported providers (such as `aimlapi`).
 * @param {string} provider
 * @param {unknown} [payload]
 * @param {CaptionIpcDeps} [deps]
 * @returns {Promise<string[]>}
 */
export async function listMultimodalModels(provider, payload = {}, deps = {}) {
    const normalizedProvider = String(provider || '').trim().toLowerCase();
    const source = Object.prototype.hasOwnProperty.call(MULTIMODAL_MODEL_PROVIDERS, normalizedProvider)
        ? MULTIMODAL_MODEL_PROVIDERS[normalizedProvider]
        : '';
    if (!source) {
        throw new CaptionRequestError(
            404,
            `Multimodal model discovery via "${normalizedProvider}" is not supported.`,
        );
    }

    const { listModels } = resolveCaptionDeps(deps);
    const status = await listModels({ ...asObject(payload), chat_completion_source: source });
    if (!Array.isArray(status?.data)) {
        throw new Error(`${normalizedProvider} model list is not an array.`);
    }

    return status.data
        .filter((/** @type {any} */ model) => modelAcceptsImages(source, model))
        .map((/** @type {any} */ model) => model.id);
}

/**
 * Creates a caption IPC client with bound dependencies for isolated unit testing.
 * @param {CaptionIpcDeps} [deps]
 */
export function createCaptionIpc(deps = {}) {
    return {
        /**
         * @param {string} provider
         * @param {unknown} payload
         * @param {CaptionRequestOptions} [options]
         */
        captionImage: (provider, payload, options = {}) => captionImage(provider, payload, options, deps),
        /**
         * @param {string} provider
         * @param {unknown} [payload]
         */
        listMultimodalModels: (provider, payload = {}) => listMultimodalModels(provider, payload, deps),
    };
}
