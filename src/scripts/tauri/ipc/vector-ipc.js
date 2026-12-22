// @ts-check

import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { commandErrorResponse } from '../../util/command-error-utils.js';
import { hostInvoke } from '../host-invoke.js';
import { fetchElectronHubModelsResponse } from './tts-ipc.js';

/**
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} InvokeFn
 */

export const SUPPORTED_VECTOR_ACTIONS = Object.freeze([
    'list',
    'insert',
    'delete',
    'query',
    'query-multi',
    'purge',
    'purge-all',
]);

export const EMBEDDING_MODEL_PROVIDERS = Object.freeze([
    'chutes',
    'nanogpt',
    'siliconflow',
    'workers_ai',
    'openrouter',
]);

const SUPPORTED_VECTOR_ACTION_SET = new Set(SUPPORTED_VECTOR_ACTIONS);
const EMBEDDING_MODEL_PROVIDER_SET = new Set(EMBEDDING_MODEL_PROVIDERS);
const VECTOR_IPC_ERROR = Symbol('vectorIpcError');

/**
 * @param {unknown} value
 * @returns {Record<string, any>}
 */
function asObject(value) {
    return value && typeof value === 'object' && !Array.isArray(value)
        ? /** @type {Record<string, any>} */ (value)
        : {};
}

/**
 * @param {unknown} value
 * @returns {string}
 */
function normalizeAction(value) {
    return String(value ?? '').trim().replace(/^\/+/, '');
}

/**
 * @param {unknown} value
 * @returns {string}
 */
function normalizeEmbeddingProvider(value) {
    const normalized = String(value ?? '').trim().toLowerCase();
    return normalized === 'workers-ai' ? 'workers_ai' : normalized;
}

/**
 * @param {number} status
 * @returns {string | undefined}
 */
export function vectorErrorCause(status) {
    if (status === 401) return 'embedding_auth_failed';
    if (status === 409) return 'vector_index_conflict';
    if (status === 429) return 'embedding_rate_limited';
    if (status >= 500) return 'embedding_unavailable';
    return undefined;
}

/**
 * @param {string} message
 * @param {number} status
 * @param {string} [cause]
 * @returns {Error & { status: number, [VECTOR_IPC_ERROR]: true }}
 */
function createVectorError(message, status, cause) {
    const error = /** @type {Error & { status: number, [VECTOR_IPC_ERROR]: true }} */ (
        cause ? new Error(message, { cause }) : new Error(message)
    );
    error.status = status;
    error[VECTOR_IPC_ERROR] = true;
    return error;
}

/**
 * @param {unknown} error
 * @returns {boolean}
 */
function isVectorIpcError(error) {
    return Boolean(error && typeof error === 'object' && VECTOR_IPC_ERROR in error);
}

/**
 * @param {string} path
 * @param {Record<string, any>} request
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<any>}
 */
async function invokeVectorCommand(path, request, invokeFn = hostInvoke) {
    try {
        const response = await invokeFn('vector_handle', {
            path,
            request,
            locale: getSillyTavernLocale(),
        });
        const status = Number(response?.status);
        const safeStatus = Number.isInteger(status) && status >= 100 && status <= 599 ? status : 500;

        if (response?.kind === 'empty') {
            if (safeStatus >= 200 && safeStatus < 300) {
                return undefined;
            }
            throw createVectorError(`Vector request failed (HTTP ${safeStatus})`, safeStatus, vectorErrorCause(safeStatus));
        }
        if (response?.kind === 'json') {
            const body = response.body ?? null;
            if (safeStatus >= 200 && safeStatus < 300) {
                return body;
            }
            const record = body && typeof body === 'object' && !Array.isArray(body)
                ? /** @type {Record<string, any>} */ (body)
                : null;
            const message = typeof record?.message === 'string' && record.message
                ? record.message
                : typeof record?.error === 'string' && record.error
                    ? record.error
                    : `Vector request failed (HTTP ${safeStatus})`;
            const cause = typeof record?.cause === 'string' && record.cause
                ? record.cause
                : vectorErrorCause(safeStatus);
            throw createVectorError(message, safeStatus, cause);
        }

        throw createVectorError('Invalid native vector response', 500, 'embedding_unavailable');
    } catch (error) {
        if (isVectorIpcError(error)) {
            throw error;
        }
        const resolved = commandErrorResponse(error);
        throw createVectorError(resolved.body, resolved.status, vectorErrorCause(resolved.status));
    }
}

/**
 * Invokes a vector index action (`list`, `insert`, `delete`, `query`, `query-multi`, `purge`, `purge-all`).
 *
 * @param {string} action
 * @param {Record<string, any>} [payload={}]
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<any>}
 */
export async function callVectorAction(action, payload = {}, invokeFn = hostInvoke) {
    const endpoint = normalizeAction(action);
    if (!SUPPORTED_VECTOR_ACTION_SET.has(endpoint)) {
        throw createVectorError(`Unsupported vector endpoint: ${endpoint}`, 404);
    }
    return invokeVectorCommand(endpoint, asObject(payload), invokeFn);
}

/**
 * Lists ElectronHub models by reusing the native `tts_handle` (`openai/electronhub/models`) command.
 *
 * @param {Record<string, any>} [payload={}]
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<any>}
 */
export async function listElectronHubModels(payload = {}, invokeFn = hostInvoke) {
    const response = await fetchElectronHubModelsResponse(asObject(payload), invokeFn);
    if (!response.ok) {
        const text = await response.text().catch(() => '');
        /** @type {Record<string, any> | null} */
        let parsed = null;
        if (text) {
            try {
                const candidate = JSON.parse(text);
                if (candidate && typeof candidate === 'object' && !Array.isArray(candidate)) {
                    parsed = candidate;
                }
            } catch {
                // Non-JSON error text falls back to raw text below.
            }
        }
        const message = typeof parsed?.message === 'string' && parsed.message
            ? parsed.message
            : typeof parsed?.error === 'string' && parsed.error
                ? parsed.error
                : text || `Failed to list embedding models (HTTP ${response.status})`;
        const cause = typeof parsed?.cause === 'string' && parsed.cause
            ? parsed.cause
            : vectorErrorCause(response.status);
        throw createVectorError(message, response.status, cause);
    }

    return await response.json();
}

/**
 * Lists remote embedding models for `chutes`, `nanogpt`, `siliconflow`, `workers_ai`, `openrouter`,
 * or `electronhub`.
 *
 * @param {string} provider
 * @param {Record<string, any>} [payload={}]
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<any>}
 */
export async function listEmbeddingModels(provider, payload = {}, invokeFn = hostInvoke) {
    const source = normalizeEmbeddingProvider(provider);
    if (source === 'electronhub') {
        return listElectronHubModels(payload, invokeFn);
    }
    if (!EMBEDDING_MODEL_PROVIDER_SET.has(source)) {
        throw createVectorError(`Unsupported embedding model provider: ${source}`, 404);
    }
    return invokeVectorCommand('models', { ...asObject(payload), source }, invokeFn);
}

/**
 * Computes KoboldCpp embeddings via the native `vector_handle` (`koboldcpp-embed`) command.
 *
 * @param {{ server?: string, items?: string[], isQuery?: boolean }} [payload={}]
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<{ embeddings: number[][], model: string }>}
 */
export async function embedKobold(payload = {}, invokeFn = hostInvoke) {
    const body = asObject(payload);
    return invokeVectorCommand('koboldcpp-embed', {
        source: 'koboldcpp',
        apiUrl: body.server,
        ...(body.isQuery === true ? { isQuery: true } : {}),
        texts: body.items,
    }, invokeFn);
}
