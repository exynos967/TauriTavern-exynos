// @ts-check

import { hostInvoke } from '../host-invoke.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { createTokenCountBroker } from '../../../tauri/main/brokers/token-count-broker.js';

const MAX_TOKEN_ID = 0xFFFF_FFFF;

export const LOCAL_TOKENIZER_MODELS = Object.freeze([
    'gpt2',
    'llama',
    'nerdstash',
    'nerdstash_v2',
    'mistral',
    'yi',
    'claude',
    'llama3',
    'gemma',
    'jamba',
    'qwen2',
    'command-r',
    'command-a',
    'nemo',
    'deepseek',
]);

const LOCAL_TOKENIZER_MODEL_SET = new Set(LOCAL_TOKENIZER_MODELS);

/**
 * @typedef {(command: string, args?: any, options?: any) => Promise<any>} TokenizerInvokeFn
 * @typedef {{
 *   base: string;
 *   suffixes: string[];
 *   stop_at?: number | null | undefined;
 *   stopAt?: number | null | undefined;
 * }} OpenAiTokenPrefixCountPayload
 * @typedef {{
 *   token_counts: number[];
 *   fallback?: boolean;
 * }} OpenAiTokenCountBatchResult
 * @typedef {{
 *   count: number;
 *   fallback?: boolean;
 * }} TextTokenCountResult
 * @typedef {{
 *   ids: number[];
 *   count: number;
 *   chunks: string[];
 *   error?: string;
 * }} EncodeTokensResult
 * @typedef {{
 *   text: string;
 *   chunks: string[];
 *   error?: string;
 * }} DecodeTokensResult
 * @typedef {{
 *   text: string;
 *   api_type?: string;
 *   url?: string;
 *   model?: string;
 *   vllm_model?: string;
 *   aphrodite_model?: string;
 * }} RemoteTextgenEncodeParams
 * @typedef {{
 *   count?: number;
 *   ids?: number[];
 *   fallback?: boolean;
 *   error?: boolean | string;
 * }} RemoteTextgenEncodeResult
 * @typedef {{
 *   text: string;
 *   value: number;
 * }} OpenAiLogitBiasEntry
 * @typedef {{
 *   invokeFn?: TokenizerInvokeFn | undefined;
 *   flushIntervalMs?: number | undefined;
 *   maxBatchRequests?: number | undefined;
 * }} TokenizerIpcOptions
 */

/** @type {WeakMap<TokenizerInvokeFn, ReturnType<typeof createTokenCountBroker>>} */
const brokersByInvoke = new WeakMap();

/**
 * @param {unknown} model
 * @returns {boolean}
 */
export function isLocalTokenizerModel(model) {
    return typeof model === 'string' && LOCAL_TOKENIZER_MODEL_SET.has(model);
}

/**
 * @param {unknown} model
 * @returns {string}
 */
function normalizeModelName(model) {
    return String(model || '');
}

/**
 * @param {unknown} text
 * @param {string} errorMessage
 * @returns {string}
 */
function normalizeText(text, errorMessage) {
    if (text === undefined) {
        return '';
    }
    if (typeof text !== 'string') {
        throw new TypeError(errorMessage);
    }
    return text;
}

/**
 * @param {unknown} ids
 * @returns {number[]}
 */
function normalizeTokenIds(ids) {
    const normalized = ids === undefined ? [] : ids;
    if (
        !Array.isArray(normalized)
        || normalized.some(id => typeof id !== 'number' || !Number.isSafeInteger(id) || id < 0 || id > MAX_TOKEN_ID)
    ) {
        throw new TypeError('Tokenizer decode body must contain non-negative 32-bit integer ids');
    }
    return normalized;
}

/**
 * @param {unknown} payload
 * @returns {{ base: string; suffixes: string[]; stop_at: number | null }}
 */
function normalizePrefixPayload(payload) {
    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
        throw new TypeError('OpenAI token prefix count body must contain a string base and string suffixes');
    }
    const record = /** @type {Record<string, unknown>} */ (payload);
    if (
        typeof record.base !== 'string'
        || !Array.isArray(record.suffixes)
        || record.suffixes.some(suffix => typeof suffix !== 'string')
    ) {
        throw new TypeError('OpenAI token prefix count body must contain a string base and string suffixes');
    }

    const rawStopAt = record.stop_at !== undefined ? record.stop_at : record.stopAt;
    const stopAt = typeof rawStopAt === 'number' && Number.isSafeInteger(rawStopAt) && rawStopAt >= 0
        ? rawStopAt
        : null;

    return {
        base: record.base,
        suffixes: /** @type {string[]} */ (record.suffixes),
        stop_at: stopAt,
    };
}

/**
 * @param {TokenizerInvokeFn} invokeFn
 * @returns {ReturnType<typeof createTokenCountBroker>}
 */
function getBrokerForInvoke(invokeFn) {
    let broker = brokersByInvoke.get(invokeFn);
    if (!broker) {
        broker = createTokenCountBroker({
            context: { safeInvoke: invokeFn },
        });
        brokersByInvoke.set(invokeFn, broker);
    }
    return broker;
}

/**
 * @param {ReturnType<typeof createTokenCountBroker>} broker
 * @param {string} model
 * @param {unknown} messages
 * @returns {Promise<{ token_count: number }>}
 */
async function countOpenAiTokensWithBroker(broker, model, messages) {
    if (!Array.isArray(messages)) {
        throw new TypeError('OpenAI token count body must be an array');
    }
    try {
        const token_count = await broker.count({
            model: normalizeModelName(model),
            messages,
        });
        return { token_count };
    } catch (error) {
        console.warn('OpenAI token count failed:', error);
        throw error;
    }
}

/**
 * @param {ReturnType<typeof createTokenCountBroker>} broker
 * @param {string} model
 * @param {unknown} messages
 * @returns {Promise<OpenAiTokenCountBatchResult>}
 */
async function countOpenAiTokenBatchWithBroker(broker, model, messages) {
    if (!Array.isArray(messages)) {
        throw new TypeError('OpenAI token count batch body must be an array');
    }
    const requests = messages.map(message => ({ messages: [message] }));
    try {
        return await broker.countBatch({
            model: normalizeModelName(model),
            requests,
        });
    } catch (error) {
        console.warn('OpenAI token count batch failed:', error);
        throw error;
    }
}

/**
 * Counts tokens for an OpenAI message sequence through the coalescing token count broker.
 * @param {string} model
 * @param {unknown[]} messages
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<{ token_count: number }>}
 */
export function countOpenAiTokens(model, messages, invokeFn = hostInvoke) {
    return countOpenAiTokensWithBroker(getBrokerForInvoke(invokeFn), model, messages);
}

/**
 * Counts OpenAI messages independently in a batch through the coalescing token count broker.
 * An empty `messages` array warms the tokenizer cache for `model`.
 * @param {string} model
 * @param {unknown[]} messages
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<OpenAiTokenCountBatchResult>}
 */
export function countOpenAiTokenBatch(model, messages, invokeFn = hostInvoke) {
    return countOpenAiTokenBatchWithBroker(getBrokerForInvoke(invokeFn), model, messages);
}

/**
 * Counts cumulative OpenAI text prefixes in one native IPC call.
 * @param {string} model
 * @param {OpenAiTokenPrefixCountPayload} payload
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<OpenAiTokenCountBatchResult>}
 */
export async function countOpenAiTokenPrefixBatch(model, payload, invokeFn = hostInvoke) {
    const normalized = normalizePrefixPayload(payload);
    const dto = {
        model: normalizeModelName(model),
        base: normalized.base,
        suffixes: normalized.suffixes,
        stop_at: normalized.stop_at,
    };

    try {
        return await invokeFn('count_openai_token_prefixes', { dto });
    } catch (error) {
        console.warn('OpenAI token prefix count failed:', error);
        throw error;
    }
}

/**
 * Counts plain text tokens with a local or OpenAI tokenizer model.
 * @param {string} model
 * @param {string | undefined} text
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<TextTokenCountResult>}
 */
export async function countTextTokens(model, text, invokeFn = hostInvoke) {
    const normalizedText = normalizeText(text, 'Tokenizer count body must contain text as a string');
    const normalizedModel = normalizeModelName(model);

    try {
        return await invokeFn('count_text_tokens', {
            dto: { model: normalizedModel, text: normalizedText },
        });
    } catch (error) {
        console.warn(`Failed to count tokens with '${normalizedModel}':`, error);
        throw error;
    }
}

/**
 * Encodes text to token ids and decoded chunks with a local or OpenAI tokenizer model.
 * Operational failures return empty results with `error` preserved for upstream compatibility.
 * @param {string} model
 * @param {string | undefined} text
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<EncodeTokensResult>}
 */
export async function encodeTokens(model, text, invokeFn = hostInvoke) {
    const normalizedText = normalizeText(text, 'Tokenizer encode body must contain text as a string');
    const normalizedModel = normalizeModelName(model);

    try {
        return await invokeFn('encode_tokens', {
            dto: { model: normalizedModel, text: normalizedText },
        });
    } catch (error) {
        const message = extractErrorText(error);
        console.error(`Failed to encode tokens with '${normalizedModel}':`, error);
        return { ids: [], count: 0, chunks: [], error: message };
    }
}

/**
 * Decodes non-negative 32-bit token ids to text and chunks with a local or OpenAI tokenizer model.
 * Operational failures return empty results with `error` preserved for upstream compatibility.
 * @param {string} model
 * @param {number[] | undefined} ids
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<DecodeTokensResult>}
 */
export async function decodeTokens(model, ids, invokeFn = hostInvoke) {
    const normalizedIds = normalizeTokenIds(ids);
    const normalizedModel = normalizeModelName(model);

    try {
        return await invokeFn('decode_tokens', {
            dto: { model: normalizedModel, ids: normalizedIds },
        });
    } catch (error) {
        const message = extractErrorText(error);
        console.error(`Failed to decode tokens with '${normalizedModel}':`, error);
        return { text: '', chunks: [], error: message };
    }
}

/**
 * Encodes text through a remote text-completion server tokenizer.
 * Marks successful results `fallback: false` so token caches may retain them; returns `{ error: true }` on failure.
 * @param {RemoteTextgenEncodeParams} params
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<RemoteTextgenEncodeResult>}
 */
export async function encodeRemoteTextgenTokens(params, invokeFn = hostInvoke) {
    try {
        const tokens = await invokeFn('encode_text_completion_tokens', {
            dto: params,
            locale: getSillyTavernLocale(),
        });
        // The server's own tokenizer made the count, so the page may keep it.
        return { ...tokens, fallback: false };
    } catch (error) {
        console.warn('Remote tokenization failed:', error);
        return { error: true };
    }
}

/**
 * Computes an OpenAI logit bias map from preset entries.
 * Returns `{}` on failure to preserve chat-completion fallback semantics.
 * @param {string} model
 * @param {OpenAiLogitBiasEntry[] | unknown} entries
 * @param {TokenizerInvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<Record<string, number>>}
 */
export async function computeOpenAiLogitBias(model, entries, invokeFn = hostInvoke) {
    const dto = {
        model: normalizeModelName(model),
        entries: Array.isArray(entries) ? entries : [],
    };

    try {
        const bias = await invokeFn('build_openai_logit_bias', { dto });
        return bias || {};
    } catch (error) {
        console.error('Failed to build logit bias:', error);
        return {};
    }
}

/**
 * Creates a tokenizer IPC client bound to a dedicated `createTokenCountBroker` and `invokeFn`.
 * @param {TokenizerIpcOptions} [options]
 */
export function createTokenizerIpc(options = {}) {
    const invokeFn = options.invokeFn ?? hostInvoke;
    /** @type {{ context: { safeInvoke: TokenizerInvokeFn }; flushIntervalMs?: number; maxBatchRequests?: number }} */
    const brokerOptions = {
        context: { safeInvoke: invokeFn },
    };
    if (options.flushIntervalMs !== undefined) {
        brokerOptions.flushIntervalMs = options.flushIntervalMs;
    }
    if (options.maxBatchRequests !== undefined) {
        brokerOptions.maxBatchRequests = options.maxBatchRequests;
    }
    const tokenCountBroker = createTokenCountBroker(brokerOptions);

    return {
        /** @param {string} model @param {unknown[]} messages */
        countOpenAiTokens: (model, messages) => countOpenAiTokensWithBroker(tokenCountBroker, model, messages),
        /** @param {string} model @param {unknown[]} messages */
        countOpenAiTokenBatch: (model, messages) => countOpenAiTokenBatchWithBroker(tokenCountBroker, model, messages),
        /** @param {string} model @param {OpenAiTokenPrefixCountPayload} payload */
        countOpenAiTokenPrefixBatch: (model, payload) => countOpenAiTokenPrefixBatch(model, payload, invokeFn),
        /** @param {string} model @param {string | undefined} text */
        countTextTokens: (model, text) => countTextTokens(model, text, invokeFn),
        /** @param {string} model @param {string | undefined} text */
        encodeTokens: (model, text) => encodeTokens(model, text, invokeFn),
        /** @param {string} model @param {number[] | undefined} ids */
        decodeTokens: (model, ids) => decodeTokens(model, ids, invokeFn),
        /** @param {RemoteTextgenEncodeParams} params */
        encodeRemoteTextgenTokens: (params) => encodeRemoteTextgenTokens(params, invokeFn),
        /** @param {string} model @param {OpenAiLogitBiasEntry[] | unknown} entries */
        computeOpenAiLogitBias: (model, entries) => computeOpenAiLogitBias(model, entries, invokeFn),
    };
}
