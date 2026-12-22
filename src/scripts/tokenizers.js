import { localforage } from '../lib.js';
import { characters, event_types, eventSource, main_api, online_status, this_chid } from '../script.js';
import { power_user, registerDebugFunction } from './power-user.js';
import { getChatCompletionModel, oai_settings as current_oai_settings } from './openai.js';
import { groups, selected_group } from './group-chats.js';
import { getStringHash } from './utils.js';
import { textgen_types, textgenerationwebui_settings as textgen_settings, getTextGenServer, getTextGenModel } from './textgen-settings.js';
import { getCurrentDreamGenModelTokenizer, getCurrentOpenRouterModelTokenizer } from './textgen-models.js';
import { getOpenAIConversationTokenCount } from './util/openai-token-count.js';
import { createSingleFlight } from './util/single-flight.js';
import { normalizeChatFileName } from './chat-payload-transport.js';
import { registerLifecycleFlushHandler } from '../tauri/main/services/lifecycle/lifecycle-flush-service.js';
import {
    countOpenAiTokenBatch,
    countOpenAiTokenPrefixBatch,
    countTextTokens,
    decodeTokens,
    encodeRemoteTextgenTokens,
    encodeTokens,
} from './tauri/ipc/tokenizer-ipc.js';

export const BYTES_PER_TOKEN = 3.35;
export { BYTES_PER_TOKEN as CHARACTERS_PER_TOKEN_RATIO };
export const TOKENIZER_WARNING_KEY = 'tokenizationWarningShown';
export const TOKENIZER_SUPPORTED_KEY = 'tokenizationSupported';

export const tokenizers = {
    NONE: 0,
    GPT2: 1,
    OPENAI: 2,
    LLAMA: 3,
    NERD: 4,
    NERD2: 5,
    API_CURRENT: 6,
    MISTRAL: 7,
    YI: 8,
    API_TEXTGENERATIONWEBUI: 9,
    API_KOBOLD: 10,
    CLAUDE: 11,
    LLAMA3: 12,
    GEMMA: 13,
    JAMBA: 14,
    QWEN2: 15,
    COMMAND_R: 16,
    NEMO: 17,
    DEEPSEEK: 18,
    COMMAND_A: 19,
    BEST_MATCH: 99,
};

const countTokenPrefixesSingleFlight = createSingleFlight();

// A list of local tokenizers that support encoding and decoding token ids.
export const ENCODE_TOKENIZERS = [
    tokenizers.LLAMA,
    tokenizers.MISTRAL,
    tokenizers.YI,
    tokenizers.LLAMA3,
    tokenizers.GEMMA,
    tokenizers.JAMBA,
    tokenizers.QWEN2,
    tokenizers.COMMAND_R,
    tokenizers.COMMAND_A,
    tokenizers.NEMO,
    tokenizers.DEEPSEEK,
    // uncomment when NovelAI releases Kayra and Clio weights, lol
    //tokenizers.NERD,
    //tokenizers.NERD2,
];

/**
 * A list of Text Completion sources that support remote tokenization.
 * Populated in initTokenziers due to circular dependencies.
 * @type {string[]}
 */
export const TEXTGEN_TOKENIZERS = [];

const TOKENIZER_MODELS = Object.freeze({
    [tokenizers.GPT2]: 'gpt2',
    [tokenizers.LLAMA]: 'llama',
    [tokenizers.NERD]: 'nerdstash',
    [tokenizers.NERD2]: 'nerdstash_v2',
    [tokenizers.MISTRAL]: 'mistral',
    [tokenizers.YI]: 'yi',
    [tokenizers.CLAUDE]: 'claude',
    [tokenizers.LLAMA3]: 'llama3',
    [tokenizers.GEMMA]: 'gemma',
    [tokenizers.JAMBA]: 'jamba',
    [tokenizers.QWEN2]: 'qwen2',
    [tokenizers.COMMAND_R]: 'command-r',
    [tokenizers.COMMAND_A]: 'command-a',
    [tokenizers.NEMO]: 'nemo',
    [tokenizers.DEEPSEEK]: 'deepseek',
});

/**
 * Resolves the backend tokenizer model name for plain-text token counting.
 * @param {number} tokenizerType
 * @returns {string | null}
 */
function resolveCountTokenizerModel(tokenizerType) {
    if (tokenizerType === tokenizers.OPENAI) {
        return '';
    }
    return TOKENIZER_MODELS[tokenizerType] ?? null;
}

/**
 * Resolves the backend tokenizer model name for encode/decode operations.
 * @param {number} tokenizerType
 * @returns {string | null}
 */
function resolveCodecTokenizerModel(tokenizerType) {
    if (tokenizerType === tokenizers.OPENAI) {
        return String(getTokenizerModel() || '');
    }
    return TOKENIZER_MODELS[tokenizerType] ?? null;
}

const textEncoder = new TextEncoder();
const objectStore = localforage.createInstance({ name: 'SillyTavern_ChatCompletions' });
// Counts are kept per chat under this prefix. Raise its version whenever a key could count
// differently, so that the obsolete buckets are removed.
const TOKEN_CACHE_PREFIX = 'tokenCache:v3:';

/**
 * The counts of the chat in use. Its bucket is written with the counts the chat used since the
 * bucket loaded, so counts of replaced messages, swipes and models leave the bucket.
 * @typedef {object} TokenCacheState
 * @property {string} chatId
 * @property {Record<string, number>} stored The bucket as it loaded.
 * @property {Record<string, number>} used The counts read or made since: the bucket to write.
 * @property {boolean} dirty Whether `used` holds counts the bucket lacks.
 * @property {Promise<void>} loaded
 */

/** @type {TokenCacheState | null} */
let tokenCacheState = null;
let bucketTasks = Promise.resolve();

/**
 * Runs bucket loads, writes and removals one at a time in the order they were queued, so that a
 * bucket is what the last of them left. A failed task fails only its own promise.
 * @param {() => Promise<void>} task
 * @returns {Promise<void>}
 */
function queueBucketTask(task) {
    const run = bucketTasks.then(task);
    bucketTasks = run.catch(() => {});
    return run;
}

function getTokenCacheStorageKey(chatId) {
    return `${TOKEN_CACHE_PREFIX}${chatId}`;
}

function normalizeTokenCacheChatId(chatId) {
    return chatId === undefined || chatId === null ? 'undefined' : String(chatId);
}

function resolveTokenCacheChatId() {
    if (selected_group) {
        const groupChatId = groups.find(x => x.id == selected_group)?.chat_id;
        if (groupChatId !== undefined && groupChatId !== null) {
            return String(groupChatId);
        }
    }

    if (this_chid !== undefined) {
        const characterChatId = characters?.[this_chid]?.chat;
        if (characterChatId !== undefined && characterChatId !== null) {
            return String(characterChatId);
        }
    }

    return 'undefined';
}

/**
 * @param {string} chatId
 * @returns {TokenCacheState}
 */
function createTokenCacheState(chatId) {
    const storageKey = getTokenCacheStorageKey(chatId);
    /** @type {TokenCacheState} */
    const state = {
        chatId,
        stored: {},
        used: {},
        dirty: false,
        loaded: queueBucketTask(async () => {
            try {
                const bucket = await objectStore.getItem(storageKey);
                if (bucket === null || bucket === undefined) {
                    return;
                }
                if (typeof bucket !== 'object' || Array.isArray(bucket)) {
                    console.warn(`Ignoring invalid token cache bucket: ${storageKey}`);
                    return;
                }
                state.stored = bucket;
            } catch (error) {
                console.warn(`Failed to load token cache bucket '${storageKey}':`, error);
            }
        }),
    };
    return state;
}

/**
 * Writes the counts the state's chat used to its bucket, when the bucket lacks some of them.
 * @param {TokenCacheState} state
 * @returns {Promise<void>}
 */
function writeTokenCache(state) {
    const storageKey = getTokenCacheStorageKey(state.chatId);
    return queueBucketTask(async () => {
        if (!state.dirty) {
            return;
        }

        // Counts made while the bucket is written make the state dirty again.
        state.dirty = false;
        try {
            await objectStore.setItem(storageKey, state.used);
        } catch (error) {
            state.dirty = true;
            console.warn(`Failed to save token cache bucket '${storageKey}':`, error);
        }
    });
}

/**
 * Forgets a chat's counts, in memory and in its bucket.
 * @param {string | undefined | null} chatId
 */
function removeTokenCache(chatId) {
    const normalizedChatId = normalizeTokenCacheChatId(chatId);
    if (tokenCacheState?.chatId === normalizedChatId) {
        tokenCacheState = null;
    }

    const storageKey = getTokenCacheStorageKey(normalizedChatId);
    void queueBucketTask(() => objectStore.removeItem(storageKey)
        .catch(error => console.warn(`Failed to remove token cache bucket '${storageKey}':`, error)));
}

/**
 * The counts of the chat. Leaving another chat for it writes that chat's bucket.
 * @param {string | undefined | null} chatId
 * @returns {TokenCacheState}
 */
function getTokenCacheState(chatId) {
    const normalizedChatId = normalizeTokenCacheChatId(chatId);
    if (tokenCacheState?.chatId !== normalizedChatId) {
        if (tokenCacheState) {
            void writeTokenCache(tokenCacheState);
        }
        tokenCacheState = createTokenCacheState(normalizedChatId);
    }
    return tokenCacheState;
}

/**
 * The count the chat's cache holds for the key. A count read is kept at the next write.
 * @param {TokenCacheState} state
 * @param {string} key
 * @returns {number | undefined}
 */
function readCachedCount(state, key) {
    const count = Object.hasOwn(state.used, key) ? state.used[key] : state.stored[key];
    if (typeof count !== 'number') {
        return undefined;
    }

    state.used[key] = count;
    return count;
}

/**
 * Keeps a count the key's tokenizer made. Fallback counts are not kept, since the next count may
 * differ.
 * @param {TokenCacheState} state
 * @param {string} key
 * @param {number} count
 */
function rememberCount(state, key, count) {
    state.used[key] = count;
    state.dirty = true;
}

/**
 * Guesstimates the token count for a string.
 * @param {string} str String to tokenize.
 * @returns {number} Token count.
 */
export function guesstimate(str) {
    return Math.ceil(textEncoder.encode(str).length / BYTES_PER_TOKEN);
}

function scheduleObsoleteTokenCacheCleanup() {
    const run = async () => {
        const keys = await objectStore.keys();
        const obsoleteKeys = keys.filter(key => key === 'tokenCache'
            || (key.startsWith('tokenCache:') && !key.startsWith(TOKEN_CACHE_PREFIX)));
        await Promise.all(obsoleteKeys.map(key => objectStore.removeItem(key)));
    };

    const runAsync = () => {
        void run().catch(error => console.warn('Failed to remove obsolete token caches:', error));
    };

    if (typeof requestIdleCallback === 'function') {
        requestIdleCallback(runAsync, { timeout: 2000 });
        return;
    }

    setTimeout(runAsync, 0);
}

/** Writes the counts of the chat in use to its bucket. */
export async function saveTokenCache() {
    if (tokenCacheState) {
        await writeTokenCache(tokenCacheState);
    }
}

async function resetTokenCache() {
    console.debug('Chat Completions: resetting token cache');
    tokenCacheState = null;
    await queueBucketTask(async () => {
        const keys = await objectStore.keys();
        const tokenCacheKeys = keys.filter(key => key === 'tokenCache' || key.startsWith('tokenCache:'));
        await Promise.all(tokenCacheKeys.map(key => objectStore.removeItem(key)));
    });

    toastr.success('Token cache cleared. Please reload the chat to re-tokenize it.');
}

/**
 * @typedef {object} Tokenizer
 * @property {number} tokenizerId - The id of the tokenizer option
 * @property {string} tokenizerKey - Internal name/key of the tokenizer
 * @property {string} tokenizerName - Human-readable detailed name of the tokenizer (as displayed in the UI)
 */

/**
 * Gets all tokenizers available to the user.
 * @returns {Tokenizer[]} Tokenizer info.
 */
export function getAvailableTokenizers() {
    const tokenizerOptions = $('#tokenizer').find('option').toArray();
    return tokenizerOptions.map(tokenizerOption => ({
        tokenizerId: Number(tokenizerOption.value),
        tokenizerKey: Object.entries(tokenizers).find(([_, value]) => value === Number(tokenizerOption.value))[0].toLocaleLowerCase(),
        tokenizerName: tokenizerOption.text,
    }));
}

/**
 * Selects tokenizer if not already selected.
 * @param {number} tokenizerId Tokenizer ID.
 */
export function selectTokenizer(tokenizerId) {
    if (tokenizerId !== power_user.tokenizer) {
        const tokenizer = getAvailableTokenizers().find(tokenizer => tokenizer.tokenizerId === tokenizerId);
        if (!tokenizer) {
            console.warn('Failed to find tokenizer with id', tokenizerId);
            return;
        }
        $('#tokenizer').val(tokenizer.tokenizerId).trigger('change');
        toastr.info(`Tokenizer: "${tokenizer.tokenizerName}" selected`);
    }
}

/**
 * Gets the friendly name of the current tokenizer.
 * @param {string} forApi API to get the tokenizer for. Defaults to the main API.
 * @returns {Tokenizer} Tokenizer info
 */
export function getFriendlyTokenizerName(forApi) {
    if (!forApi) {
        forApi = main_api;
    }

    const tokenizerOption = $('#tokenizer').find(':selected');
    let tokenizerId = Number(tokenizerOption.val());
    let tokenizerName = tokenizerOption.text();

    if (forApi !== 'openai' && tokenizerId === tokenizers.BEST_MATCH) {
        tokenizerId = getTokenizerBestMatch(forApi);

        switch (tokenizerId) {
            case tokenizers.API_TEXTGENERATIONWEBUI:
                tokenizerName = 'API (Text Completion)';
                break;
            default:
                tokenizerName = $(`#tokenizer option[value="${tokenizerId}"]`).text();
                break;
        }
    }

    tokenizerName = forApi == 'openai'
        ? getTokenizerModel()
        : tokenizerName;

    tokenizerId = forApi == 'openai'
        ? tokenizers.OPENAI
        : tokenizerId;

    const tokenizerKey = Object.entries(tokenizers).find(([_, value]) => value === tokenizerId)[0].toLocaleLowerCase();

    return { tokenizerName, tokenizerKey, tokenizerId };
}

/**
 * Gets the best tokenizer for the current API.
 * @param {string} forApi API to get the tokenizer for. Defaults to the main API.
 * @returns {number} Tokenizer type.
 */
export function getTokenizerBestMatch(forApi) {
    if (!forApi) {
        forApi = main_api;
    }

    if (forApi === 'textgenerationwebui' || forApi === 'koboldhorde') {
        // Try to use the API tokenizer if possible:
        // - API must be connected
        // - Tokenizer haven't reported an error previously
        const hasTokenizerError = sessionStorage.getItem(TOKENIZER_WARNING_KEY);
        const hasValidEndpoint = sessionStorage.getItem(TOKENIZER_SUPPORTED_KEY);
        const isConnected = online_status !== 'no_connection';
        const isTokenizerSupported = TEXTGEN_TOKENIZERS.includes(textgen_settings.type) && (textgen_settings.type !== textgen_types.OOBA || hasValidEndpoint);

        if (!hasTokenizerError && isConnected) {
            if (forApi === 'textgenerationwebui' && isTokenizerSupported) {
                return tokenizers.API_TEXTGENERATIONWEBUI;
            }
            if (forApi === 'textgenerationwebui' && textgen_settings.type === textgen_types.OPENROUTER) {
                return getCurrentOpenRouterModelTokenizer();
            }
            if (forApi === 'textgenerationwebui' && textgen_settings.type === textgen_types.DREAMGEN) {
                return getCurrentDreamGenModelTokenizer();
            }
        }

        if (forApi === 'textgenerationwebui') {
            const model = String(getTextGenModel() || online_status).toLowerCase();
            if (model.includes('llama3') || model.includes('llama-3')) {
                return tokenizers.LLAMA3;
            }
            if (model.includes('mistral') || model.includes('mixtral')) {
                return tokenizers.MISTRAL;
            }
            if (model.includes('gemma')) {
                return tokenizers.GEMMA;
            }
            if (model.includes('nemo') || model.includes('pixtral')) {
                return tokenizers.NEMO;
            }
            if (model.includes('deepseek')) {
                return tokenizers.DEEPSEEK;
            }
            if (model.includes('yi')) {
                return tokenizers.YI;
            }
            if (model.includes('jamba')) {
                return tokenizers.JAMBA;
            }
            if (model.includes('command-r')) {
                return tokenizers.COMMAND_R;
            }
            if (model.includes('command-a')) {
                return tokenizers.COMMAND_A;
            }
            if (model.includes('qwen2')) {
                return tokenizers.QWEN2;
            }
        }

        return tokenizers.LLAMA;
    }

    return tokenizers.NONE;
}

// Get the current remote tokenizer API based on the current text generation API.
function currentRemoteTokenizerAPI() {
    switch (main_api) {
        case 'textgenerationwebui':
            return tokenizers.API_TEXTGENERATIONWEBUI;
        default:
            return tokenizers.NONE;
    }
}

/**
 * Best match and the current API's tokenizer depend on the main API and its connection, so a count
 * resolves them once, before its cache lookup.
 * @param {number} selection
 * @returns {number}
 */
function resolveTokenizer(selection) {
    switch (selection) {
        case tokenizers.BEST_MATCH:
            return getTokenizerBestMatch(main_api);
        case tokenizers.API_CURRENT:
            return currentRemoteTokenizerAPI();
        default:
            return selection;
    }
}

/**
 * A text completion server tokenizes with the model it serves.
 * @param {number} tokenizerType Resolved tokenizer type.
 * @param {string} str
 * @param {number} padding
 * @returns {string}
 */
function getTextTokenCacheKey(tokenizerType, str, padding) {
    const modelHash = tokenizerType === tokenizers.API_TEXTGENERATIONWEBUI
        ? getStringHash(getTextGenModel() || online_status).toString()
        : '';
    return `${tokenizerType}-${getStringHash(str)}${modelHash}+${padding}`;
}

/**
 * A text's count, and whether a fallback made it in place of the tokenizer: a guesstimate or
 * another tokenizer after the tokenizer failed, or the backend's fallback tokenizer while the
 * model's own cannot be downloaded.
 * @typedef {{ count: number, fallback: boolean }} TextTokenCount
 */

/**
 * Calls the underlying tokenizer model to the token count for a string.
 * @param {number} type Tokenizer type, resolved.
 * @param {string} str String to tokenize.
 * @returns {TextTokenCount} Token count.
 */
function callTokenizer(type, str) {
    if (type === tokenizers.NONE) return { count: guesstimate(str), fallback: false };

    switch (type) {
        case tokenizers.API_TEXTGENERATIONWEBUI:
            return countTokensFromTextgenAPI(str);
        default: {
            const model = resolveCountTokenizerModel(type);
            if (model === null) {
                console.warn('Unknown tokenizer type', type);
                return { count: apiFailureTokenCount(str), fallback: true };
            }
            return countTokensFromServer(model, str);
        }
    }
}

/**
 * Calls the underlying tokenizer model to the token count for a string.
 * @param {number} type Tokenizer type, resolved.
 * @param {string} str String to tokenize.
 * @returns {Promise<TextTokenCount>} Token count.
 */
function callTokenizerAsync(type, str) {
    return new Promise(resolve => {
        if (type === tokenizers.NONE) {
            return resolve({ count: guesstimate(str), fallback: false });
        }

        switch (type) {
            case tokenizers.API_TEXTGENERATIONWEBUI:
                return countTokensFromTextgenAPI(str, resolve);
            default: {
                const model = resolveCountTokenizerModel(type);
                if (model === null) {
                    console.warn('Unknown tokenizer type', type);
                    return resolve({ count: apiFailureTokenCount(str), fallback: true });
                }
                return countTokensFromServer(model, str, resolve);
            }
        }
    });
}

/**
 * Gets the token count for a string using the current model tokenizer.
 * @param {string} str String to tokenize
 * @param {number | undefined} padding Optional padding tokens. Defaults to 0.
 * @returns {Promise<number>} Token count.
 */
export async function getTokenCountAsync(str, padding = undefined) {
    if (typeof str !== 'string' || !str?.length) {
        return 0;
    }

    let tokenizerType = power_user.tokenizer;

    if (main_api === 'openai') {
        if (padding === power_user.token_padding) {
            // For main "shadow" prompt building
            tokenizerType = tokenizers.NONE;
        } else {
            // For extensions and WI
            return counterWrapperOpenAIAsync(str);
        }
    }

    tokenizerType = resolveTokenizer(tokenizerType);

    if (padding === undefined) {
        padding = 0;
    }

    const cacheState = getTokenCacheState(resolveTokenCacheChatId());
    await cacheState.loaded;
    const cacheKey = getTextTokenCacheKey(tokenizerType, str, padding);
    const cachedCount = readCachedCount(cacheState, cacheKey);
    if (cachedCount !== undefined) {
        return cachedCount;
    }

    const { count, fallback } = await callTokenizerAsync(tokenizerType, str);
    const result = count + padding;

    if (isNaN(result)) {
        console.warn('Token count calculation returned NaN');
        return 0;
    }

    if (!fallback) {
        rememberCount(cacheState, cacheKey, result);
    }
    return result;
}

/**
 * Gets the token count for a string using the current model tokenizer.
 * @param {string} str String to tokenize
 * @param {number | undefined} padding Optional padding tokens. Defaults to 0.
 * @returns {number} Token count.
 * @deprecated Use getTokenCountAsync instead.
 */
export function getTokenCount(str, padding = undefined) {
    if (typeof str !== 'string' || !str?.length) {
        return 0;
    }

    let tokenizerType = power_user.tokenizer;

    if (main_api === 'openai') {
        if (padding === power_user.token_padding) {
            // For main "shadow" prompt building
            tokenizerType = tokenizers.NONE;
        } else {
            // For extensions and WI
            return counterWrapperOpenAI(str);
        }
    }

    tokenizerType = resolveTokenizer(tokenizerType);

    if (padding === undefined) {
        padding = 0;
    }

    const cacheState = getTokenCacheState(resolveTokenCacheChatId());
    const cacheKey = getTextTokenCacheKey(tokenizerType, str, padding);
    const cachedCount = readCachedCount(cacheState, cacheKey);
    if (cachedCount !== undefined) {
        return cachedCount;
    }

    const { count, fallback } = callTokenizer(tokenizerType, str);
    const result = count + padding;

    if (isNaN(result)) {
        console.warn('Token count calculation returned NaN');
        return 0;
    }

    if (!fallback) {
        rememberCount(cacheState, cacheKey, result);
    }
    return result;
}

/**
 * Gets the token count for a string using the OpenAI tokenizer.
 * @param {string} text Text to tokenize.
 * @returns {number} Token count.
 * @deprecated Use counterWrapperOpenAIAsync instead.
 */
function counterWrapperOpenAI(text) {
    const message = { content: text };
    return countTokensOpenAI(message, true);
}

/**
 * Gets the token count for a string using the OpenAI tokenizer.
 * @param {string} text Text to tokenize.
 * @returns {Promise<number>} Token count.
 */
function counterWrapperOpenAIAsync(text) {
    const message = { content: text };
    return countTokensOpenAIAsync(message, true);
}

/**
 * Gets exact token counts for multiple strings using the active tokenizer.
 * Results preserve input order and match individual getTokenCountAsync calls.
 * @param {string[]} strings Strings to tokenize.
 * @param {number | undefined} padding Optional padding tokens.
 * @returns {Promise<number[]>} Token counts in input order.
 */
export async function getTokenCountsAsync(strings, padding = undefined) {
    if (!Array.isArray(strings)) {
        throw new TypeError('getTokenCountsAsync expects an array');
    }

    if (main_api === 'openai' && padding !== power_user.token_padding) {
        const messages = strings.map(text => ({ content: text }));
        const counts = await countOpenAIMessageTokensBatchAsync(messages);
        return counts.map((count, index) => strings[index]?.length ? count : 0);
    }

    return Promise.all(strings.map(text => getTokenCountAsync(text, padding)));
}

/**
 * Gets estimated token counts for cumulative prefixes without sending every expanded prefix.
 * @param {string} base Initial prefix shared by every result.
 * @param {string[]} suffixes Suffixes appended cumulatively in input order.
 * @param {number | undefined} padding Optional padding tokens.
 * @param {number | undefined} stopAt Threshold in the same units as getTokenCountAsync.
 * @returns {Promise<number[]>} Estimated token counts for each cumulative prefix.
 */
export async function getTokenPrefixCountsAsync(base, suffixes, padding = undefined, stopAt = undefined) {
    if (typeof base !== 'string' || !Array.isArray(suffixes)) {
        throw new TypeError('getTokenPrefixCountsAsync expects a string base and an array of suffixes');
    }

    if (main_api === 'openai' && padding !== power_user.token_padding && globalThis.__TAURITAVERN__) {
        const model = getTokenizerModel();

        try {
            const requestPayload = { base, suffixes, stop_at: stopAt };
            const requestKey = `${model}\n${JSON.stringify(requestPayload)}`;
            const data = await countTokenPrefixesSingleFlight(
                requestKey,
                () => countOpenAiTokenPrefixBatch(model, requestPayload),
            );

            if (Array.isArray(data?.token_counts) && data.token_counts.length === suffixes.length) {
                return data.token_counts;
            }
        } catch (error) {
            console.warn('OpenAI token prefix count request failed, using exact batch fallback:', error);
        }
    }

    const prefixes = [];
    let prefix = base;
    for (const suffix of suffixes) {
        prefix += suffix;
        prefixes.push(prefix);
    }
    return getTokenCountsAsync(prefixes, padding);
}

/**
 * The model name the tokenizer endpoints count with. The backend resolves it to a tokenizer, and
 * counts names it does not know with o200k.
 * @param {ChatCompletionSettings|null} settings Chat-completion settings to take the model from.
 * @returns {string} Model name.
 */
export function getTokenizerModel(settings = null) {
    if (!settings && main_api === 'textgenerationwebui' && textgen_settings.type === textgen_types.OPENROUTER) {
        return textgen_settings.openrouter_model;
    }
    return getChatCompletionModel(settings ?? current_oai_settings);
}

export async function warmTokenizerCache() {
    if (!globalThis.__TAURITAVERN__ || main_api !== 'openai') {
        return;
    }

    try {
        // An empty batch counts nothing; it prepares the model's tokenizer before the first count.
        await countOpenAiTokenBatch(getTokenizerModel(), []);
    } catch (error) {
        console.warn('TauriTavern tokenizer warm-up failed:', error);
    }
}

function guesstimateOpenAiMessageTokenCount(message) {
    if (!message || typeof message !== 'object' || Array.isArray(message)) {
        return 0;
    }

    const content = message.content;
    if (typeof content === 'string') {
        return guesstimate(content);
    }

    if (Array.isArray(content)) {
        let text = '';
        for (const part of content) {
            if (typeof part === 'string') {
                text += part;
                continue;
            }

            if (part && typeof part === 'object' && typeof part.text === 'string') {
                text += part.text;
            }
        }

        return text ? guesstimate(text) : 0;
    }

    return 0;
}

/**
 * The counts of the messages the cache missed, from a count-batch response or, without a valid
 * response, guesstimated. Keeps the counts the model's own tokenizer made.
 * @param {TokenCacheState} cacheState
 * @param {object[]} misses Messages the cache missed.
 * @param {string[]} missKeys Their cache keys.
 * @param {any} data The response, or null when the request failed.
 * @returns {number[]} Counts in the order of `misses`.
 */
function settleMessageTokenCounts(cacheState, misses, missKeys, data) {
    const valid = Array.isArray(data?.token_counts)
        && data.token_counts.length === misses.length
        && data.token_counts.every(Number.isFinite);
    if (data && !valid) {
        console.warn('OpenAI token count batch returned an invalid response, using guesstimate fallback');
    }

    return misses.map((message, index) => {
        if (!valid) {
            return guesstimateOpenAiMessageTokenCount(message);
        }
        if (data.fallback === false) {
            rememberCount(cacheState, missKeys[index], data.token_counts[index]);
        }
        return data.token_counts[index];
    });
}

/**
 * @param {any[] | Object} messages
 * @deprecated Use countTokensOpenAIAsync instead.
 */
export function countTokensOpenAI(messages, full = false) {
    const model = getTokenizerModel();
    const cacheState = getTokenCacheState(resolveTokenCacheChatId());

    if (!Array.isArray(messages)) {
        messages = [messages];
    }

    const counts = [];

    const cacheMisses = [];
    const cacheMissKeys = [];

    for (const message of messages) {
        const hash = getStringHash(JSON.stringify(message));
        const cacheKey = `${model}-${hash}`;
        const cachedCount = readCachedCount(cacheState, cacheKey);

        if (cachedCount !== undefined) {
            counts.push(cachedCount);
        }

        else {
            cacheMisses.push(message);
            cacheMissKeys.push(cacheKey);
        }
    }

    if (cacheMisses.length) {
        // Tauri IPC is asynchronous; return guesstimate fallback immediately while warming the cache.
        void countOpenAiTokenBatch(model, cacheMisses).then(
            data => {
                settleMessageTokenCounts(cacheState, cacheMisses, cacheMissKeys, data);
            },
            error => {
                console.warn('OpenAI token count batch request failed, using guesstimate fallback:', error);
            },
        );

        counts.push(...settleMessageTokenCounts(cacheState, cacheMisses, cacheMissKeys, null));
    }

    return getOpenAIConversationTokenCount(counts, full);
}

/**
 * Returns the token count for a message using the OpenAI tokenizer.
 * @param {object[]|object} messages
 * @param {boolean} full
 * @param {ChatCompletionSettings|null} settings Optional chat-completion settings for model-specific tokenization.
 * @returns {Promise<number>} Token count.
 */
export async function countTokensOpenAIAsync(messages, full = false, settings = null) {
    if (!Array.isArray(messages)) {
        messages = [messages];
    }

    const counts = await countOpenAIMessageTokensBatchAsync(messages, settings);
    return getOpenAIConversationTokenCount(counts, full);
}

/**
 * Counts OpenAI-style messages independently in one batch while preserving order.
 * @param {object[]} messages Messages to count independently.
 * @param {ChatCompletionSettings|null} settings Optional model settings.
 * @returns {Promise<number[]>} Per-message token counts.
 */
export async function countOpenAIMessageTokensBatchAsync(messages, settings = null) {
    const model = getTokenizerModel(settings);
    const cacheState = getTokenCacheState(resolveTokenCacheChatId());
    await cacheState.loaded;
    const counts = new Array(messages.length);

    const cacheMisses = [];
    const cacheMissKeys = [];
    const cacheMissIndices = [];

    for (let index = 0; index < messages.length; index++) {
        const message = messages[index];
        const hash = getStringHash(JSON.stringify(message));
        const cacheKey = `${model}-${hash}`;
        const cachedCount = readCachedCount(cacheState, cacheKey);

        if (cachedCount !== undefined) {
            counts[index] = cachedCount;
        }

        else {
            cacheMisses.push(message);
            cacheMissKeys.push(cacheKey);
            cacheMissIndices.push(index);
        }
    }

    if (cacheMisses.length) {
        let data = null;

        try {
            data = await countOpenAiTokenBatch(model, cacheMisses);
        } catch (error) {
            console.warn('OpenAI token count batch request failed, using guesstimate fallback:', error);
        }

        settleMessageTokenCounts(cacheState, cacheMisses, cacheMissKeys, data)
            .forEach((count, index) => {
                counts[cacheMissIndices[index]] = count;
            });
    }

    return counts;
}

/**
 * The count of a count-text response. Without a valid response, the tokenizer failed and a
 * fallback counts the text.
 * @param {any} data The response, or null when the request failed.
 * @param {string} str The text.
 * @param {function} [resolve] Resolves the count, when counting asynchronously.
 * @returns {TextTokenCount | null} The count, when counting synchronously.
 */
function settleTokenCount(data, str, resolve) {
    if (!data?.error && typeof data?.count === 'number') {
        const result = { count: data.count, fallback: data.fallback !== false };
        resolve?.(result);
        return result;
    }

    if (typeof resolve === 'function') {
        void apiFailureTokenCountAsync(str).then(count => resolve({ count, fallback: true }), error => {
            console.warn('Tokenizer fallback failed, using guesstimate:', error);
            resolve({ count: guesstimate(str), fallback: true });
        });
        return null;
    }

    return { count: apiFailureTokenCount(str), fallback: true };
}

/**
 * Count tokens using the host tokenizer IPC.
 * @param {string} model Backend tokenizer model name.
 * @param {string} str String to tokenize.
 * @param {function} [resolve] Promise resolve function.
 * @returns {TextTokenCount | null} The count, when counting synchronously.
 */
function countTokensFromServer(model, str, resolve) {
    if (typeof resolve !== 'function') {
        return { count: guesstimate(str), fallback: true };
    }

    void countTextTokens(model, str).then(
        data => settleTokenCount(data, str, resolve),
        () => settleTokenCount(null, str, resolve),
    );
    return null;
}

function getTextgenAPITokenizationParams(str) {
    return {
        text: str,
        api_type: textgen_settings.type,
        url: getTextGenServer(),
        model: getTextGenModel(),
        vllm_model: textgen_settings.vllm_model,
        aphrodite_model: textgen_settings.aphrodite_model,
    };
}

/**
 * Count tokens using the AI provider's API.
 * @param {string} str String to tokenize.
 * @param {function} [resolve] Promise resolve function.
 * @returns {TextTokenCount | null} The count, when counting synchronously.
 */
function countTokensFromTextgenAPI(str, resolve) {
    if (typeof resolve !== 'function') {
        return { count: guesstimate(str), fallback: true };
    }

    void encodeRemoteTextgenTokens(getTextgenAPITokenizationParams(str)).then(
        data => settleTokenCount(data, str, resolve),
        () => settleTokenCount(null, str, resolve),
    );
    return null;
}

function recordTokenizerFailure() {
    console.error('Error counting tokens');
    let shouldTryAgain = false;

    if (!sessionStorage.getItem(TOKENIZER_WARNING_KEY)) {
        const bestMatchBefore = getTokenizerBestMatch(main_api);
        sessionStorage.setItem(TOKENIZER_WARNING_KEY, String(true));
        const bestMatchAfter = getTokenizerBestMatch(main_api);
        if (bestMatchBefore === tokenizers.API_TEXTGENERATIONWEBUI && bestMatchBefore !== bestMatchAfter) {
            shouldTryAgain = true;
        }
    }

    return shouldTryAgain && power_user.tokenizer === tokenizers.BEST_MATCH;
}

function apiFailureTokenCount(str) {
    if (recordTokenizerFailure()) {
        return getTokenCount(str);
    }

    return guesstimate(str);
}

async function apiFailureTokenCountAsync(str) {
    if (recordTokenizerFailure()) {
        return getTokenCountAsync(str);
    }

    return guesstimate(str);
}

function unwrapEncodedTokenIds(data) {
    if (data?.error) {
        throw new Error(String(data.error));
    }
    if (!Array.isArray(data?.ids)) {
        throw new Error('Tokenizer response does not contain token ids');
    }

    const ids = data.ids;
    if (Array.isArray(data.chunks)) {
        Object.defineProperty(ids, 'chunks', { value: data.chunks });
    }
    return ids;
}

async function encodeTextTokensAsync(model, str) {
    return unwrapEncodedTokenIds(await encodeTokens(model, str));
}

async function encodeRemoteTextgenTokensAsync(params) {
    return unwrapEncodedTokenIds(await encodeRemoteTextgenTokens(params));
}

/**
 * Encodes a string to tokens using the host tokenizer IPC.
 * @param {number} tokenizerType Tokenizer type.
 * @param {string} str String to tokenize.
 * @returns {number[]} Array of token ids.
 * @deprecated Synchronous tokenization is unsupported over Tauri IPC; use getTextTokensAsync instead.
 */
export function getTextTokens(tokenizerType, str) {
    switch (tokenizerType) {
        case tokenizers.API_CURRENT:
            return getTextTokens(currentRemoteTokenizerAPI(), str);
        case tokenizers.API_TEXTGENERATIONWEBUI:
            return [];
        default: {
            const model = resolveCodecTokenizerModel(tokenizerType);
            if (model === null) {
                apiFailureTokenCount(str);
                console.warn('Unknown tokenizer type', tokenizerType);
                return [];
            }
            return [];
        }
    }
}

/**
 * Encodes a string to token ids without relying on synchronous XHR.
 * @param {number} tokenizerType Tokenizer type.
 * @param {string} str String to tokenize.
 * @returns {Promise<number[]>} Array of token ids.
 */
export async function getTextTokensAsync(tokenizerType, str) {
    switch (tokenizerType) {
        case tokenizers.NONE:
            return [];
        case tokenizers.API_CURRENT:
            return getTextTokensAsync(currentRemoteTokenizerAPI(), str);
        case tokenizers.API_TEXTGENERATIONWEBUI:
            return encodeRemoteTextgenTokensAsync(getTextgenAPITokenizationParams(str));
        default: {
            const model = resolveCodecTokenizerModel(tokenizerType);
            if (model === null) {
                throw new Error(`Tokenizer type ${tokenizerType} does not support encoding`);
            }
            return encodeTextTokensAsync(model, str);
        }
    }
}

/**
 * Decodes token ids to text using the host tokenizer IPC.
 * @param {number} tokenizerType Tokenizer type.
 * @param {number[]} ids Array of token ids
 * @returns {({ text: string, chunks?: string[] })} Decoded token text as a single string and individual chunks (if available).
 * @deprecated Synchronous decoding is unsupported over Tauri IPC; use decodeTextTokensAsync instead.
 */
export function decodeTextTokens(tokenizerType, ids) {
    // Currently, neither remote API can decode, but this may change in the future. Put this guard here to be safe
    if (tokenizerType === tokenizers.API_CURRENT) {
        return decodeTextTokens(tokenizers.NONE, ids);
    }
    if (tokenizerType === tokenizers.API_TEXTGENERATIONWEBUI) {
        console.warn('This tokenizer type does not support decoding', tokenizerType);
        return { text: '', chunks: [] };
    }
    const model = resolveCodecTokenizerModel(tokenizerType);
    if (model === null) {
        console.warn('Unknown tokenizer type', tokenizerType);
        return { text: '', chunks: [] };
    }
    return { text: '', chunks: [] };
}

/**
 * Decodes token ids to text using the host tokenizer IPC asynchronously.
 * @param {number} tokenizerType Tokenizer type.
 * @param {number[]} ids Array of token ids
 * @returns {Promise<{ text: string, chunks: string[] }>} Decoded token text as a single string and individual chunks (if available).
 */
export async function decodeTextTokensAsync(tokenizerType, ids) {
    if (tokenizerType === tokenizers.NONE) {
        return { text: '', chunks: [] };
    }
    // Currently, neither remote API can decode, but this may change in the future. Put this guard here to be safe
    if (tokenizerType === tokenizers.API_CURRENT) {
        return decodeTextTokensAsync(tokenizers.NONE, ids);
    }
    if (tokenizerType === tokenizers.API_TEXTGENERATIONWEBUI) {
        console.warn('This tokenizer type does not support decoding', tokenizerType);
        return { text: '', chunks: [] };
    }
    const model = resolveCodecTokenizerModel(tokenizerType);
    if (model === null) {
        console.warn('Unknown tokenizer type', tokenizerType);
        return { text: '', chunks: [] };
    }
    try {
        const data = await decodeTokens(model, ids);
        return {
            text: data?.text ?? '',
            chunks: Array.isArray(data?.chunks) ? data.chunks : [],
        };
    } catch (error) {
        console.warn('Failed to decode text tokens:', error);
        return { text: '', chunks: [] };
    }
}

export async function initTokenizers() {
    TEXTGEN_TOKENIZERS.push(
        textgen_types.OOBA,
        textgen_types.TABBY,
        textgen_types.KOBOLDCPP,
        textgen_types.LLAMACPP,
        textgen_types.VLLM,
        textgen_types.APHRODITE,
    );
    eventSource.on(event_types.ONLINE_STATUS_CHANGED, async () => {
        // Clear tokenizer warning when (re)connecting to an LLM backend that supports tokenization
        if (main_api === 'textgenerationwebui' && TEXTGEN_TOKENIZERS.includes(textgen_settings.type)) {
            sessionStorage.removeItem(TOKENIZER_WARNING_KEY);
        }
    });
    scheduleObsoleteTokenCacheCleanup();
    eventSource.on(event_types.CHAT_CHANGED, chatId => {
        getTokenCacheState(chatId);
    });
    eventSource.on(event_types.CHAT_DELETED, removeTokenCache);
    eventSource.on(event_types.GROUP_CHAT_DELETED, removeTokenCache);
    // The renamed chat counts again under its new name.
    eventSource.on(event_types.CHAT_RENAMED, ({ oldFileName }) => removeTokenCache(normalizeChatFileName(oldFileName)));
    registerLifecycleFlushHandler('token-cache', saveTokenCache);
    registerDebugFunction('resetTokenCache', 'Reset token cache', 'Purges the calculated token counts. Use this if you want to force a full re-tokenization of all chats or suspect the token counts are wrong.', resetTokenCache);
}
