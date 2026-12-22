import { restoreNumericInput, showNumericAdjustments } from './dom-handlers.js';
import { onDocumentInput } from './tauri/document-input-dispatch.js';
import { initSortableList } from './sortable-list.js';
import { toUserFacingErrorText } from './util/user-facing-error.js';
import {
    abortStatusCheck,
    eventSource,
    event_types,
    getStoppingStrings,
    isConnectionValidationSuspended,
    main_api,
    max_context,
    online_status,
    resultCheckStatus,
    saveSettingsDebounced,
    setGenerationParamsFromPreset,
    setOnlineStatus,
    startStatusLoading,
    substituteParams,
} from '../script.js';
import { deriveTemplatesFromChatTemplate } from './chat-templates.js';
import { t } from './i18n.js';
import { autoSelectInstructPreset, selectContextPreset, selectInstructPreset } from './instruct-mode.js';
import { BIAS_CACHE, createNewLogitBiasEntry, displayLogitBias, getLogitBiasListResult, getLogitBiasListResultAsync } from './logit-bias.js';

import { power_user, registerDebugFunction } from './power-user.js';
import { getActiveManualApiSamplers, loadApiSelectedSamplers, isSamplerManualPriorityEnabled } from './samplerSelect.js';
import { SECRET_KEYS, readSecretState, writeSecret } from './secrets.js';
import { getEventSourceStream } from './sse-stream.js';
import { checkTextCompletionStatus, generateTextCompletion, getTextCompletionProps } from './tauri/ipc/ai-generation-ipc.js';
import { textCompletionTypes } from '../tauri/main/adapters/st/host-availability.js';
import { applySavedModelProviders, getCurrentDreamGenModelTokenizer, getCurrentOpenRouterModelTokenizer, loadAphroditeModels, loadDreamGenModels, loadFeatherlessModels, loadGenericModels, loadInfermaticAIModels, loadLlamaCppModels, loadMancerModels, loadOllamaModels, loadOpenRouterModels, loadTabbyModels, loadTogetherAIModels, loadVllmModels, updateModelProvidersWarning } from './textgen-models.js';
import { ENCODE_TOKENIZERS, TEXTGEN_TOKENIZERS, TOKENIZER_SUPPORTED_KEY, getTextTokens, getTextTokensAsync, getTokenizerBestMatch, tokenizers } from './tokenizers.js';
import { AbortReason } from './util/AbortReason.js';
import { capturePresetRevisions } from './util/preset-revision-store.js';
import { onlyUnique, arraysEqual, isObject } from './utils.js';
import { isDrawerHydrated, onDrawerHydrated } from '../tauri/main/services/drawer-runtime/drawer-hydrator.js';

export const textgen_types = {
    OOBA: 'ooba',
    MANCER: 'mancer',
    VLLM: 'vllm',
    APHRODITE: 'aphrodite',
    TABBY: 'tabby',
    KOBOLDCPP: 'koboldcpp',
    TOGETHERAI: 'togetherai',
    LLAMACPP: 'llamacpp',
    OLLAMA: 'ollama',
    INFERMATICAI: 'infermaticai',
    DREAMGEN: 'dreamgen',
    OPENROUTER: 'openrouter',
    FEATHERLESS: 'featherless',
    HUGGINGFACE: 'huggingface',
    GENERIC: 'generic',
};

const {
    GENERIC,
    MANCER,
    VLLM,
    APHRODITE,
    TABBY,
    TOGETHERAI,
    OOBA,
    OLLAMA,
    LLAMACPP,
    INFERMATICAI,
    DREAMGEN,
    OPENROUTER,
    KOBOLDCPP,
    HUGGINGFACE,
    FEATHERLESS,
} = textgen_types;

const LLAMACPP_DEFAULT_ORDER = [
    'penalties',
    'dry',
    'top_n_sigma',
    'top_k',
    'typ_p',
    'top_p',
    'min_p',
    'xtc',
    'temperature',
    'adaptive_p',
];
const OOBA_DEFAULT_ORDER = [
    'repetition_penalty',
    'presence_penalty',
    'frequency_penalty',
    'dry',
    'temperature',
    'dynamic_temperature',
    'quadratic_sampling',
    'top_n_sigma',
    'top_k',
    'top_p',
    'typical_p',
    'epsilon_cutoff',
    'eta_cutoff',
    'tfs',
    'top_a',
    'min_p',
    'mirostat',
    'xtc',
    'encoder_repetition_penalty',
    'no_repeat_ngram',
];
export const APHRODITE_DEFAULT_ORDER = [
    'dry',
    'penalties',
    'no_repeat_ngram',
    'temperature',
    'top_nsigma',
    'top_p_top_k',
    'top_a',
    'min_p',
    'tfs',
    'eta_cutoff',
    'epsilon_cutoff',
    'typical_p',
    'quadratic',
    'xtc',
];
const BIAS_KEY = '#textgenerationwebui_api-settings';

// Maybe let it be configurable in the future?
// (7 days later) The future has come.
const MANCER_SERVER_KEY = 'mancer_server';
const MANCER_SERVER_DEFAULT = 'https://neuro.mancer.tech';
export let MANCER_SERVER = localStorage.getItem(MANCER_SERVER_KEY) ?? MANCER_SERVER_DEFAULT;
export let TOGETHERAI_SERVER = 'https://api.together.xyz';
export let INFERMATICAI_SERVER = 'https://api.totalgpt.ai';
export let DREAMGEN_SERVER = 'https://dreamgen.com';
export let OPENROUTER_SERVER = 'https://openrouter.ai/api';
export let FEATHERLESS_SERVER = 'https://api.featherless.ai/v1';

export const SERVER_INPUTS = {
    [textgen_types.OOBA]: '#textgenerationwebui_api_url_text',
    [textgen_types.VLLM]: '#vllm_api_url_text',
    [textgen_types.APHRODITE]: '#aphrodite_api_url_text',
    [textgen_types.TABBY]: '#tabby_api_url_text',
    [textgen_types.KOBOLDCPP]: '#koboldcpp_api_url_text',
    [textgen_types.LLAMACPP]: '#llamacpp_api_url_text',
    [textgen_types.OLLAMA]: '#ollama_api_url_text',
    [textgen_types.HUGGINGFACE]: '#huggingface_api_url_text',
    [textgen_types.GENERIC]: '#generic_api_url_text',
};

const KOBOLDCPP_ORDER = [6, 0, 1, 3, 4, 2, 5];
export const textgenerationwebui_settings = {
    temp: 0.7,
    temperature_last: true,
    top_p: 0.5,
    top_k: 40,
    top_a: 0,
    tfs: 1,
    epsilon_cutoff: 0,
    eta_cutoff: 0,
    typical_p: 1,
    min_p: 0,
    rep_pen: 1.2,
    rep_pen_range: 0,
    rep_pen_decay: 0,
    rep_pen_slope: 1,
    no_repeat_ngram_size: 0,
    penalty_alpha: 0,
    num_beams: 1,
    length_penalty: 1,
    min_length: 0,
    encoder_rep_pen: 1,
    freq_pen: 0,
    presence_pen: 0,
    skew: 0,
    do_sample: true,
    early_stopping: false,
    dynatemp: false,
    min_temp: 0,
    max_temp: 2.0,
    dynatemp_exponent: 1.0,
    smoothing_factor: 0.0,
    smoothing_curve: 1.0,
    dry_allowed_length: 2,
    dry_multiplier: 0.0,
    dry_base: 1.75,
    dry_sequence_breakers: '["\\n", ":", "\\"", "*"]',
    dry_penalty_last_n: 0,
    max_tokens_second: 0,
    seed: -1,
    preset: 'Default',
    add_bos_token: true,
    stopping_strings: [],
    //truncation_length: 2048,
    ban_eos_token: false,
    skip_special_tokens: true,
    include_reasoning: true,
    streaming: false,
    mirostat_mode: 0,
    mirostat_tau: 5,
    mirostat_eta: 0.1,
    guidance_scale: 1,
    negative_prompt: '',
    grammar_string: '',
    json_schema: null,
    json_schema_allow_empty: false,
    banned_tokens: '',
    global_banned_tokens: '',
    send_banned_tokens: true,
    sampler_priority: OOBA_DEFAULT_ORDER,
    samplers: LLAMACPP_DEFAULT_ORDER,
    samplers_priorities: APHRODITE_DEFAULT_ORDER,
    ignore_eos_token: false,
    spaces_between_special_tokens: true,
    speculative_ngram: false,
    type: textgen_types.OOBA,
    mancer_model: 'mytholite',
    togetherai_model: 'Gryphe/MythoMax-L2-13b',
    infermaticai_model: '',
    ollama_model: '',
    openrouter_model: 'openrouter/auto',
    openrouter_providers: [],
    openrouter_quantizations: [],
    vllm_model: '',
    aphrodite_model: '',
    dreamgen_model: 'lucid-v1-extra-large/text',
    tabby_model: '',
    llamacpp_model: '',
    sampler_order: KOBOLDCPP_ORDER,
    logit_bias: [],
    n: 1,
    server_urls: {},
    custom_model: '',
    bypass_status_check: false,
    openrouter_allow_fallbacks: true,
    xtc_threshold: 0.1,
    xtc_probability: 0,
    nsigma: 0.0,
    min_keep: 0,
    featherless_model: '',
    generic_model: '',
    extensions: {},
    adaptive_target: -0.01,
    adaptive_decay: 0.9,
};

export {
    showSamplerControls as showTGSamplerControls,
};

export let textgenerationwebui_banned_in_macros = [];

export let textgenerationwebui_presets = [];
export let textgenerationwebui_preset_names = [];

export const setting_names = [
    'temp',
    'temperature_last',
    'rep_pen',
    'rep_pen_range',
    'rep_pen_decay',
    'rep_pen_slope',
    'no_repeat_ngram_size',
    'top_k',
    'top_p',
    'top_a',
    'tfs',
    'epsilon_cutoff',
    'eta_cutoff',
    'typical_p',
    'min_p',
    'penalty_alpha',
    'num_beams',
    'length_penalty',
    'min_length',
    'dynatemp',
    'min_temp',
    'max_temp',
    'dynatemp_exponent',
    'smoothing_factor',
    'smoothing_curve',
    'dry_allowed_length',
    'dry_multiplier',
    'dry_base',
    'dry_sequence_breakers',
    'dry_penalty_last_n',
    'max_tokens_second',
    'encoder_rep_pen',
    'freq_pen',
    'presence_pen',
    'skew',
    'do_sample',
    'early_stopping',
    'seed',
    'add_bos_token',
    'ban_eos_token',
    'skip_special_tokens',
    'include_reasoning',
    'streaming',
    'mirostat_mode',
    'mirostat_tau',
    'mirostat_eta',
    'guidance_scale',
    'negative_prompt',
    'grammar_string',
    'json_schema',
    'banned_tokens',
    'global_banned_tokens',
    'send_banned_tokens',
    'ignore_eos_token',
    'spaces_between_special_tokens',
    'speculative_ngram',
    'sampler_order',
    'sampler_priority',
    'samplers',
    'samplers_priorities',
    'n',
    'logit_bias',
    'custom_model',
    'bypass_status_check',
    'openrouter_allow_fallbacks',
    'xtc_threshold',
    'xtc_probability',
    'nsigma',
    'min_keep',
    'generic_model',
    'extensions',
    'json_schema_allow_empty',
    'adaptive_target',
    'adaptive_decay',
];

const DYNATEMP_SUPPORTED_TYPES = ['ooba', 'mancer', 'koboldcpp', 'tabby', 'llamacpp', 'aphrodite'];

export function validateTextGenUrl() {
    const selector = SERVER_INPUTS[textgenerationwebui_settings.type];

    if (!selector) {
        return;
    }

    const control = $(selector);
    const url = String(control.val()).trim();
    const formattedUrl = formatTextGenURL(url);

    if (!formattedUrl) {
        toastr.error(t`Enter a valid API URL`, 'Text Completion API');
        return;
    }

    control.val(formattedUrl);
}

/**
 * Gets the API URL for the selected text generation type.
 * @param {string} type If it's set, ignores active type
 * @returns {string} API URL
 */
export function getTextGenServer(type = null) {
    const selectedType = type ?? textgenerationwebui_settings.type;
    switch (selectedType) {
        case FEATHERLESS:
            return FEATHERLESS_SERVER;
        case MANCER:
            return MANCER_SERVER;
        case TOGETHERAI:
            return TOGETHERAI_SERVER;
        case INFERMATICAI:
            return INFERMATICAI_SERVER;
        case DREAMGEN:
            return DREAMGEN_SERVER;
        case OPENROUTER:
            return OPENROUTER_SERVER;
        default:
            return textgenerationwebui_settings.server_urls[selectedType] ?? '';
    }
}

async function selectPreset(name) {
    const preset = textgenerationwebui_presets[textgenerationwebui_preset_names.indexOf(name)];

    if (!preset) {
        return;
    }

    textgenerationwebui_settings.preset = name;
    const adjustments = [];
    setGenerationParamsFromPreset(preset, adjustments);
    for (const name of setting_names) {
        const value = preset[name];
        setSettingByName(name, value, adjustments);
    }
    showNumericAdjustments(adjustments);
    BIAS_CACHE.delete(BIAS_KEY);
    displayLogitBias(preset.logit_bias, BIAS_KEY);
    saveSettingsDebounced();
}

export function formatTextGenURL(value) {
    try {
        const noFormatTypes = [MANCER, TOGETHERAI, INFERMATICAI, DREAMGEN, OPENROUTER];
        if (noFormatTypes.includes(textgenerationwebui_settings.type)) {
            return value;
        }

        const url = new URL(value);
        return url.toString();
    } catch {
        // Just using URL as a validation check
    }
    return null;
}

function convertPresets(presets) {
    return Array.isArray(presets) ? presets.map((p) => JSON.parse(p)) : [];
}

function getTokenizerForTokenIds() {
    const bestMatchTokenizer = getTokenizerBestMatch('textgenerationwebui');
    if (bestMatchTokenizer === tokenizers.API_TEXTGENERATIONWEBUI) {
        return tokenizers.API_CURRENT;
    }

    if (power_user.tokenizer === tokenizers.API_CURRENT && TEXTGEN_TOKENIZERS.includes(textgenerationwebui_settings.type)) {
        return tokenizers.API_CURRENT;
    }

    if (ENCODE_TOKENIZERS.includes(power_user.tokenizer)) {
        return power_user.tokenizer;
    }

    if (textgenerationwebui_settings.type === OPENROUTER) {
        return getCurrentOpenRouterModelTokenizer();
    }

    if (textgenerationwebui_settings.type === DREAMGEN) {
        return getCurrentDreamGenModelTokenizer();
    }

    return tokenizers.LLAMA;
}

/**
 * Collects and consumes ban sequences for the current generation turn.
 * Clears `textgenerationwebui_banned_in_macros` once when active.
 * @param {TextCompletionSettings} settings Text completion settings to use
 * @returns {string[] | null} Ban sequence lines, or null if disabled/empty
 */
function consumeCustomTokenBanSequences(settings) {
    if (!settings.send_banned_tokens || (!settings.banned_tokens && !settings.global_banned_tokens && !textgenerationwebui_banned_in_macros.length)) {
        return null;
    }

    const sequences = []
        .concat((settings.banned_tokens || '').split('\n'))
        .concat((settings.global_banned_tokens || '').split('\n'))
        .concat(textgenerationwebui_banned_in_macros)
        .filter(x => x.length > 0)
        .filter(onlyUnique)
        .map(x => substituteParams(x));

    //debug
    if (textgenerationwebui_banned_in_macros.length) {
        console.log('=== Found banned word sequences in the macros:', textgenerationwebui_banned_in_macros, 'Resulting array of banned sequences (will be used this generation turn):', sequences);
    }

    //clean old temporary bans found in macros before, for the next generation turn.
    textgenerationwebui_banned_in_macros = [];

    return sequences;
}

/**
 * Handles JSON integer array and quoted string ban entries without tokenization.
 * @param {string} line Ban entry line
 * @param {number[]} banned_tokens Accumulator for banned token ids
 * @param {string[]} banned_strings Accumulator for banned strings
 * @returns {boolean} True if handled without invoking a tokenizer
 */
function parseNonTokenizedBanLine(line, banned_tokens, banned_strings) {
    // Raw token ids, JSON serialized
    if (line.startsWith('[') && line.endsWith(']')) {
        try {
            const tokens = JSON.parse(line);

            if (Array.isArray(tokens) && tokens.every(t => Number.isInteger(t))) {
                banned_tokens.push(...tokens);
            } else {
                throw new Error('Not an array of integers');
            }
        } catch (err) {
            console.log(`Failed to parse bad word token list: ${line}`, err);
        }
        return true;
    }

    if (line.startsWith('"') && line.endsWith('"')) {
        // Remove the enclosing quotes
        banned_strings.push(line.slice(1, -1));
        return true;
    }

    return false;
}

/**
 * Formats accumulated banned token ids and strings into the generation payload shape.
 * @param {number[]} banned_tokens
 * @param {string[]} banned_strings
 * @returns {TokenBanResult}
 */
function formatCustomTokenBans(banned_tokens, banned_strings) {
    return {
        banned_tokens: banned_tokens.filter(onlyUnique).map(x => String(x)).join(','),
        banned_strings,
    };
}

/**
 * Gets the custom token bans from settings and macros.
 * @param {TextCompletionSettings} settings Text completion settings to use
 * @typedef {{banned_tokens: string, banned_strings: string[]}} TokenBanResult
 * @returns {TokenBanResult} String with comma-separated banned token IDs
 * @deprecated Use getCustomTokenBansAsync instead.
 */
function getCustomTokenBans(settings = null) {
    settings = settings ?? textgenerationwebui_settings;
    const sequences = consumeCustomTokenBanSequences(settings);
    if (!sequences) {
        return {
            banned_tokens: '',
            banned_strings: [],
        };
    }

    const tokenizer = getTokenizerForTokenIds();
    const banned_tokens = [];
    const banned_strings = [];

    for (const line of sequences) {
        if (parseNonTokenizedBanLine(line, banned_tokens, banned_strings)) {
            continue;
        }
        try {
            const tokens = getTextTokens(tokenizer, line);
            banned_tokens.push(...tokens);
        } catch {
            console.log(`Could not tokenize raw text: ${line}`);
        }
    }

    return formatCustomTokenBans(banned_tokens, banned_strings);
}

/**
 * Gets the custom token bans from settings and macros asynchronously.
 * @param {TextCompletionSettings} settings Text completion settings to use
 * @returns {Promise<TokenBanResult>} String with comma-separated banned token IDs
 */
async function getCustomTokenBansAsync(settings = null) {
    settings = settings ?? textgenerationwebui_settings;
    const sequences = consumeCustomTokenBanSequences(settings);
    if (!sequences) {
        return {
            banned_tokens: '',
            banned_strings: [],
        };
    }

    const tokenizer = getTokenizerForTokenIds();
    const banned_tokens = [];
    const banned_strings = [];

    for (const line of sequences) {
        if (parseNonTokenizedBanLine(line, banned_tokens, banned_strings)) {
            continue;
        }
        try {
            const tokens = await getTextTokensAsync(tokenizer, line);
            banned_tokens.push(...tokens);
        } catch {
            console.log(`Could not tokenize raw text: ${line}`);
        }
    }

    return formatCustomTokenBans(banned_tokens, banned_strings);
}

/**
 * Sets the banned strings kill switch toggle.
 * @param {boolean} isEnabled Kill switch state
 * @param {string} title Label title
 */
function toggleBannedStringsKillSwitch(isEnabled, title) {
    $('#send_banned_tokens_textgenerationwebui').prop('checked', isEnabled);
    $('#send_banned_tokens_label').find('.menu_button').toggleClass('toggleEnabled', isEnabled).prop('title', title);
    textgenerationwebui_settings.send_banned_tokens = isEnabled;
    saveSettingsDebounced();
}

/**
 * Creates a logit bias map accumulator callback for text completion presets.
 * @returns {{ result: Record<string, number>, addBias: (bias: number, sequence: number[]) => Record<string, number> | undefined }}
 */
function createLogitBiasAccumulator() {
    const result = {};

    /**
     * Adds bias to the logit bias object.
     * @param {number} bias
     * @param {number[]} sequence
     * @returns {Record<string, number> | undefined} Accumulated logit bias object
     */
    function addBias(bias, sequence) {
        if (!Array.isArray(sequence) || sequence.length === 0) {
            return;
        }

        for (const logit of sequence) {
            const key = String(logit);
            result[key] = bias;
        }

        return result;
    }

    return { result, addBias };
}

/**
 * Calculates logit bias object from the logit bias list.
 * @param {TextCompletionSettings} settings Text completion settings
 * @returns {object} Logit bias object
 * @deprecated Use calculateLogitBiasAsync instead.
 */
function calculateLogitBias(settings = null) {
    settings = settings ?? textgenerationwebui_settings;

    if (!Array.isArray(settings.logit_bias) || settings.logit_bias.length === 0) {
        return {};
    }

    const tokenizer = getTokenizerForTokenIds();
    const { result, addBias } = createLogitBiasAccumulator();
    getLogitBiasListResult(settings.logit_bias, tokenizer, addBias);
    return result;
}

/**
 * Calculates logit bias object from the logit bias list asynchronously.
 * @param {TextCompletionSettings} settings Text completion settings
 * @returns {Promise<object>} Logit bias object
 */
async function calculateLogitBiasAsync(settings = null) {
    settings = settings ?? textgenerationwebui_settings;

    if (!Array.isArray(settings.logit_bias) || settings.logit_bias.length === 0) {
        return {};
    }

    const tokenizer = getTokenizerForTokenIds();
    const { result, addBias } = createLogitBiasAccumulator();
    await getLogitBiasListResultAsync(settings.logit_bias, tokenizer, addBias);
    return result;
}

let textGenSettingsLoaded = false;

function syncTextGenRmApiDom() {
    if (!textGenSettingsLoaded || !isDrawerHydrated('rm_api_block')) {
        return;
    }

    for (const [type, selector] of Object.entries(SERVER_INPUTS)) {
        const control = $(selector);
        control.val(textgenerationwebui_settings.server_urls[type] ?? '').off('input.ttTextGenUrl').on('input.ttTextGenUrl', function () {
            textgenerationwebui_settings.server_urls[type] = String($(this).val()).trim();
            saveSettingsDebounced();
        });
    }

    $('#textgen_type').val(textgenerationwebui_settings.type);
    applySavedModelProviders('#openrouter_providers_text', textgenerationwebui_settings.openrouter_providers);
    $('#openrouter_quantizations_text').val(textgenerationwebui_settings.openrouter_quantizations).trigger('change');
    showSamplerControls(textgenerationwebui_settings.type);
}

function syncTextGenLeftNavDom(adjustments = []) {
    if (!textGenSettingsLoaded || !isDrawerHydrated('left-nav-panel')) {
        return;
    }

    $('#settings_preset_textgenerationwebui').empty();
    for (const name of textgenerationwebui_preset_names) {
        const option = document.createElement('option');
        option.value = name;
        option.innerText = name;
        $('#settings_preset_textgenerationwebui').append(option);
    }

    if (textgenerationwebui_settings.preset) {
        $('#settings_preset_textgenerationwebui').val(textgenerationwebui_settings.preset);
    }

    for (const i of setting_names) {
        const value = textgenerationwebui_settings[i];
        setSettingByName(i, value, adjustments);
    }

    showSamplerControls(textgenerationwebui_settings.type);
    BIAS_CACHE.delete(BIAS_KEY);
    displayLogitBias(textgenerationwebui_settings.logit_bias, BIAS_KEY);
}

export async function loadTextGenSettings(data, loadedSettings, adjustments = []) {
    capturePresetRevisions(data?.preset_revisions);
    await loadApiSelectedSamplers();
    textgenerationwebui_presets = convertPresets(data.textgenerationwebui_presets);
    textgenerationwebui_preset_names = data.textgenerationwebui_preset_names ?? [];
    Object.assign(textgenerationwebui_settings, loadedSettings.textgenerationwebui_settings ?? {});

    if (loadedSettings.api_server_textgenerationwebui) {
        for (const type of Object.keys(SERVER_INPUTS)) {
            textgenerationwebui_settings.server_urls[type] = loadedSettings.api_server_textgenerationwebui;
        }
        delete loadedSettings.api_server_textgenerationwebui;
    }

    if (loadedSettings.api_use_mancer_webui) {
        textgenerationwebui_settings.type = MANCER;
    }

    textgenerationwebui_settings.type = textCompletionTypes.resolve(textgenerationwebui_settings.type);
    textGenSettingsLoaded = true;

    syncTextGenLeftNavDom(adjustments);
    syncTextGenRmApiDom();

    registerDebugFunction('change-mancer-url', 'Change Mancer base URL', 'Change Mancer API server base URL', () => {
        const result = prompt(`Enter Mancer base URL\nDefault: ${MANCER_SERVER_DEFAULT}`, MANCER_SERVER);

        if (result) {
            localStorage.setItem(MANCER_SERVER_KEY, result);
            MANCER_SERVER = result;
        }
    });
}

const SAMPLER_ORDER_CONFIGS = {
    sampler_order: { containerId: 'koboldcpp_order', resetId: 'koboldcpp_default_order', attr: 'id', defaults: KOBOLDCPP_ORDER, insertMissing: false },
    samplers: { containerId: 'llamacpp_samplers_sortable', resetId: 'llamacpp_samplers_default_order', attr: 'name', defaults: LLAMACPP_DEFAULT_ORDER, insertMissing: true },
    sampler_priority: { containerId: 'sampler_priority_container', resetId: 'textgenerationwebui_default_order', attr: 'name', defaults: OOBA_DEFAULT_ORDER, insertMissing: true },
    samplers_priorities: { containerId: 'sampler_priority_container_aphrodite', resetId: 'aphrodite_default_order', attr: 'name', defaults: APHRODITE_DEFAULT_ORDER, insertMissing: true },
};

/**
 * Sorts sampler items in a container by the given order array.
 * @param {string} settingKey
 * @param {any[]} orderArray
 */
function sortSamplerItemsByOrder(settingKey, orderArray) {
    const cfg = SAMPLER_ORDER_CONFIGS[settingKey];
    console.debug('Preset samplers order: ', orderArray);
    const $container = $(`#${cfg.containerId}`);
    for (const itemKey of orderArray) {
        const $item = $container.find(`[data-${cfg.attr}="${itemKey}"]`).detach();
        $container.append($item);
    }
}

function saveSamplerOrder(settingKey) {
    const cfg = SAMPLER_ORDER_CONFIGS[settingKey];
    textgenerationwebui_settings[settingKey] = $(`#${cfg.containerId}`).children().map((_, item) => $(item).data(cfg.attr)).get();
    saveSettingsDebounced();
}

const TEXTGEN_STATUS_HANDLERS = {
    [MANCER]: { load: loadMancerModels, status: () => textgenerationwebui_settings.mancer_model },
    [TOGETHERAI]: { load: loadTogetherAIModels, status: () => textgenerationwebui_settings.togetherai_model },
    [OLLAMA]: { load: loadOllamaModels, status: () => textgenerationwebui_settings.ollama_model || t`Connected` },
    [INFERMATICAI]: { load: loadInfermaticAIModels, status: () => textgenerationwebui_settings.infermaticai_model },
    [DREAMGEN]: { load: loadDreamGenModels, status: () => textgenerationwebui_settings.dreamgen_model },
    [OPENROUTER]: { load: loadOpenRouterModels, status: () => textgenerationwebui_settings.openrouter_model },
    [VLLM]: { load: loadVllmModels, status: () => textgenerationwebui_settings.vllm_model },
    [APHRODITE]: { load: loadAphroditeModels, status: () => textgenerationwebui_settings.aphrodite_model },
    [FEATHERLESS]: { load: loadFeatherlessModels, status: () => textgenerationwebui_settings.featherless_model },
    [TABBY]: { load: loadTabbyModels, status: (data) => textgenerationwebui_settings.tabby_model || data?.result },
    [LLAMACPP]: { load: loadLlamaCppModels, status: (data) => textgenerationwebui_settings.llamacpp_model || data?.result || t`Connected` },
    [GENERIC]: { load: loadGenericModels, status: (data) => textgenerationwebui_settings.generic_model || data?.result || t`Connected` },
};

const getTextGenApiKeyInputs = () => [
    ['api_key_mancer', SECRET_KEYS.MANCER],
    ['api_key_vllm', SECRET_KEYS.VLLM],
    ['api_key_aphrodite', SECRET_KEYS.APHRODITE],
    ['api_key_tabby', SECRET_KEYS.TABBY],
    ['api_key_togetherai', SECRET_KEYS.TOGETHERAI],
    ['api_key_ooba', SECRET_KEYS.OOBA],
    ['api_key_infermaticai', SECRET_KEYS.INFERMATICAI],
    ['api_key_dreamgen', SECRET_KEYS.DREAMGEN],
    ['api_key_openrouter-tg', SECRET_KEYS.OPENROUTER],
    ['api_key_koboldcpp', SECRET_KEYS.KOBOLDCPP],
    ['api_key_llamacpp', SECRET_KEYS.LLAMACPP],
    ['api_key_featherless', SECRET_KEYS.FEATHERLESS],
    ['api_key_huggingface', SECRET_KEYS.HUGGINGFACE],
    ['api_key_generic', SECRET_KEYS.GENERIC],
];

const TEXTGEN_MODEL_SETTING_KEYS = {
    [OOBA]: { key: 'custom_model', optional: true },
    [GENERIC]: { key: 'generic_model', optional: true },
    [MANCER]: { key: 'mancer_model' },
    [TOGETHERAI]: { key: 'togetherai_model' },
    [INFERMATICAI]: { key: 'infermaticai_model' },
    [DREAMGEN]: { key: 'dreamgen_model' },
    [OPENROUTER]: { key: 'openrouter_model' },
    [VLLM]: { key: 'vllm_model' },
    [APHRODITE]: { key: 'aphrodite_model' },
    [FEATHERLESS]: { key: 'featherless_model' },
    [TABBY]: { key: 'tabby_model', optional: true },
    [LLAMACPP]: { key: 'llamacpp_model', optional: true },
};

async function getStatusTextgen() {
    const endpoint = getTextGenServer();

    if (!endpoint) {
        console.warn('No endpoint for status check');
        setOnlineStatus('no_connection');
        return resultCheckStatus();
    }

    // Clear logit bias cache
    BIAS_CACHE.delete(BIAS_KEY);

    if ([textgen_types.GENERIC, textgen_types.OOBA].includes(textgenerationwebui_settings.type) && textgenerationwebui_settings.bypass_status_check) {
        setOnlineStatus(t`Status check bypassed`);
        return resultCheckStatus();
    }

    try {
        const response = await checkTextCompletionStatus({
            api_server: endpoint,
            api_type: textgenerationwebui_settings.type,
        }, {
            signal: abortStatusCheck.signal,
        });

        const data = await response.json();

        const statusHandler = TEXTGEN_STATUS_HANDLERS[textgenerationwebui_settings.type];
        if (statusHandler) {
            statusHandler.load(data?.data);
            setOnlineStatus(statusHandler.status(data));
        } else {
            setOnlineStatus(data?.result);
        }

        if (!online_status) {
            setOnlineStatus('no_connection');
        }

        power_user.chat_template_hash = '';

        // Determine instruct mode preset
        const autoSelected = autoSelectInstructPreset(online_status);

        const supportsTokenization = response.headers.get('x-supports-tokenization') === 'true';
        supportsTokenization ? sessionStorage.setItem(TOKENIZER_SUPPORTED_KEY, 'true') : sessionStorage.removeItem(TOKENIZER_SUPPORTED_KEY);

        const wantsInstructDerivation = !autoSelected && (power_user.instruct.enabled && power_user.instruct_derived);
        const wantsContextDerivation = !autoSelected && power_user.context_derived;
        const wantsContextSize = power_user.context_size_derived;
        const supportsChatTemplate = [textgen_types.KOBOLDCPP, textgen_types.LLAMACPP].includes(textgenerationwebui_settings.type);

        if (supportsChatTemplate && (wantsInstructDerivation || wantsContextDerivation || wantsContextSize)) {
            const model = textgenerationwebui_settings.type === textgen_types.LLAMACPP
                ? textgenerationwebui_settings.llamacpp_model
                : undefined;

            const response = await getTextCompletionProps({
                api_server: endpoint,
                api_type: textgenerationwebui_settings.type,
                model: model,
            });

            if (response.ok) {
                const data = await response.json();
                if (data) {
                    const { chat_template, chat_template_hash } = data;
                    power_user.chat_template_hash = chat_template_hash;

                    if (wantsContextSize && 'default_generation_settings' in data) {
                        const backend_max_context = data.default_generation_settings.n_ctx;
                        if (backend_max_context && typeof backend_max_context === 'number') {
                            const old_value = max_context;
                            const adjustments = [];
                            if (max_context !== backend_max_context) {
                                setGenerationParamsFromPreset({ max_length: backend_max_context }, adjustments);
                            }
                            if (old_value !== max_context) {
                                if (adjustments.length) {
                                    showNumericAdjustments(adjustments);
                                } else {
                                    console.log(`Auto-switched max context from ${old_value} to ${max_context}`);
                                    toastr.info(`${old_value} ⇒ ${max_context}`, 'Context Size Changed');
                                }
                            }
                        }
                    }
                    console.log(`We have chat template ${chat_template.split('\n')[0]}...`);
                    const savedTemplate = power_user.model_templates_mappings[chat_template_hash];
                    const derivedTemplate = await deriveTemplatesFromChatTemplate(chat_template, chat_template_hash);
                    const { context, instruct } = savedTemplate ?? derivedTemplate;

                    if (wantsContextDerivation && context) {
                        selectContextPreset(context, { isAuto: true });
                    }
                    if (wantsInstructDerivation && power_user.instruct.enabled && instruct) {
                        selectInstructPreset(instruct, { isAuto: true });
                    }
                }
            }
        }

        // We didn't get a 200 status code, but the endpoint has an explanation. Which means it DID connect, but I digress.
        if (online_status === 'no_connection' && data.response) {
            toastr.error(data.response, t`API Error`, { timeOut: 5000, preventDuplicates: true });
        }
    } catch (err) {
        if (err instanceof AbortReason) {
            console.info('Status check aborted.', err.reason);
        } else {
            console.error('Error getting status', err);

        }
        setOnlineStatus('no_connection');
    }

    return resultCheckStatus();
}

export function initTextGenSettings() {
    const onTextGenSettingInput = function () {
        const isCheckbox = this.type === 'checkbox';
        const isText = this.type === 'text' || this.tagName === 'TEXTAREA';
        const id = this.getAttribute('x-setting-id');

        if (isCheckbox) {
            textgenerationwebui_settings[id] = this.checked;
        }
        else if (isText) {
            textgenerationwebui_settings[id] = $(this).val();
        }
        else {
            const value = Number($(this).val());
            $(`#${id}_counter_textgenerationwebui`).val(value);
            textgenerationwebui_settings[id] = value;
            //special handling for vLLM/Aphrodite using -1 as disabled instead of 0
            if (this.id === 'top_k_textgenerationwebui' && [INFERMATICAI, APHRODITE, VLLM].includes(textgenerationwebui_settings.type) && value === 0) {
                textgenerationwebui_settings[id] = -1;
                $(this).val(-1);
            }
        }
        saveSettingsDebounced();
    };

    for (const i of setting_names) {
        const elementId = `${i}_textgenerationwebui`;
        document.getElementById(elementId)?.setAttribute('x-setting-id', i);
        onDocumentInput(`#${elementId}`, onTextGenSettingInput);
    }

    const stampSettingIds = (scopeEl) => {
        for (const i of setting_names) {
            const elementId = `${i}_textgenerationwebui`;
            scopeEl.querySelector(`#${CSS.escape(elementId)}`)?.setAttribute('x-setting-id', i);
        }
    };

    onDrawerHydrated('left-nav-panel', (panel) => {
        stampSettingIds(panel);

        $('#send_banned_tokens_textgenerationwebui').on('change', function () {
            const checked = !!$(this).prop('checked');
            toggleBannedStringsKillSwitch(checked,
                checked
                    ? t`Banned tokens/strings are being sent in the request.`
                    : t`Banned tokens/strings are NOT being sent in the request.`);
        });

        for (const [settingKey, cfg] of Object.entries(SAMPLER_ORDER_CONFIGS)) {
            initSortableList(document.getElementById(cfg.containerId), () => saveSamplerOrder(settingKey));
            $(`#${cfg.resetId}`).on('click', function () {
                textgenerationwebui_settings[settingKey] = cfg.defaults;
                sortSamplerItemsByOrder(settingKey, cfg.defaults);
                saveSettingsDebounced();
            });
        }

        $('#tabby_json_schema').on('input', function () {
            const json_schema_string = String($(this).val());

            if (json_schema_string) {
                try {
                    textgenerationwebui_settings.json_schema = JSON.parse(json_schema_string);
                } catch {
                    textgenerationwebui_settings.json_schema = null;
                }
            } else {
                textgenerationwebui_settings.json_schema = null;
            }

            saveSettingsDebounced();
        });

        $('#settings_preset_textgenerationwebui').on('change', async function () {
            const presetName = $(this).val();
            await selectPreset(presetName);
            await eventSource.emit(event_types.PRESET_CHANGED, { apiId: 'textgenerationwebui', name: presetName });
        });

        $('#samplerResetButton').off('click').on('click', function () {
            const inputs = {
                'temp_textgenerationwebui': 1,
                'top_k_textgenerationwebui': [INFERMATICAI, APHRODITE, VLLM].includes(textgenerationwebui_settings.type) ? -1 : 0,
                'top_p_textgenerationwebui': 1,
                'min_p_textgenerationwebui': 0,
                'rep_pen_textgenerationwebui': 1,
                'rep_pen_range_textgenerationwebui': 0,
                'rep_pen_decay_textgenerationwebui': 0,
                'dynatemp_textgenerationwebui': false,
                'seed_textgenerationwebui': -1,
                'ban_eos_token_textgenerationwebui': false,
                'do_sample_textgenerationwebui': true,
                'add_bos_token_textgenerationwebui': true,
                'temperature_last_textgenerationwebui': true,
                'skip_special_tokens_textgenerationwebui': true,
                'include_reasoning_textgenerationwebui': true,
                'top_a_textgenerationwebui': 0,
                'top_a_counter_textgenerationwebui': 0,
                'mirostat_mode_textgenerationwebui': 0,
                'mirostat_tau_textgenerationwebui': 5,
                'mirostat_eta_textgenerationwebui': 0.1,
                'tfs_textgenerationwebui': 1,
                'epsilon_cutoff_textgenerationwebui': 0,
                'eta_cutoff_textgenerationwebui': 0,
                'encoder_rep_pen_textgenerationwebui': 1,
                'freq_pen_textgenerationwebui': 0,
                'presence_pen_textgenerationwebui': 0,
                'skew_textgenerationwebui': 0,
                'no_repeat_ngram_size_textgenerationwebui': 0,
                'speculative_ngram_textgenerationwebui': false,
                'min_length_textgenerationwebui': 0,
                'num_beams_textgenerationwebui': 1,
                'length_penalty_textgenerationwebui': 1,
                'penalty_alpha_textgenerationwebui': 0,
                'typical_p_textgenerationwebui': 1, // Added entry
                'guidance_scale_textgenerationwebui': 1,
                'smoothing_factor_textgenerationwebui': 0,
                'smoothing_curve_textgenerationwebui': 1,
                'dry_allowed_length_textgenerationwebui': 2,
                'dry_multiplier_textgenerationwebui': 0,
                'dry_base_textgenerationwebui': 1.75,
                'dry_penalty_last_n_textgenerationwebui': 0,
                'xtc_threshold_textgenerationwebui': 0.1,
                'xtc_probability_textgenerationwebui': 0,
                'nsigma_textgenerationwebui': 0,
                'min_keep_textgenerationwebui': 0,
                'adaptive_target_textgenerationwebui': -0.01,
                'adaptive_decay_textgenerationwebui': 0.9,
            };

            for (const [id, value] of Object.entries(inputs)) {
                const inputElement = $(`#${id}`);
                const valueToSet = typeof value === 'boolean' ? String(value) : value;
                if (inputElement.prop('type') === 'checkbox') {
                    inputElement.prop('checked', value).trigger('input');
                } else if (inputElement.prop('type') === 'number') {
                    inputElement.val(valueToSet).trigger('input');
                } else {
                    inputElement.val(valueToSet).trigger('input');
                }
            }
        });

        $('#textgen_logit_bias_new_entry').on('click', () => createNewLogitBiasEntry(textgenerationwebui_settings.logit_bias, BIAS_KEY));

        syncTextGenLeftNavDom();
    });

    onDrawerHydrated('rm_api_block', (panel) => {
        stampSettingIds(panel);

        $('#textgen_type').on('change', function () {
            const type = String($(this).val());
            textgenerationwebui_settings.type = type;

            if ([VLLM, APHRODITE, INFERMATICAI].includes(textgenerationwebui_settings.type)) {
                $('#mirostat_mode_textgenerationwebui').attr('step', 2); //Aphro disallows mode 1
                $('#do_sample_textgenerationwebui').prop('checked', true); //Aphro should always do sample; 'otherwise set temp to 0 to mimic no sample'
                $('#ban_eos_token_textgenerationwebui').prop('checked', false); //Aphro should not ban EOS, just ignore it; 'add token '2' to ban list do to this'
                //special handling for vLLM/Aphrodite topK -1 disable state
                $('#top_k_textgenerationwebui').attr('min', -1);
                if ($('#top_k_textgenerationwebui').val() === '0' || textgenerationwebui_settings.top_k === 0) {
                    $('#top_k_textgenerationwebui').val('-1');
                }
            } else {
                $('#mirostat_mode_textgenerationwebui').attr('step', 1);
                //undo special vLLM/Aphrodite setup for topK
                $('#top_k_textgenerationwebui').attr('min', 0);
                if ($('#top_k_textgenerationwebui').val() === '-1' || textgenerationwebui_settings.top_k === -1) {
                    $('#top_k_textgenerationwebui').val('0');
                }
            }
            $('#mirostat_mode_textgenerationwebui, #top_k_textgenerationwebui').trigger('input');

            showSamplerControls(type);
            setOnlineStatus('no_connection');
            BIAS_CACHE.delete(BIAS_KEY);

            $('#main_api').trigger('change');

            if (!isConnectionValidationSuspended() && (!SERVER_INPUTS[type] || textgenerationwebui_settings.server_urls[type])) {
                $('#api_button_textgenerationwebui').trigger('click');
            }

            saveSettingsDebounced();
        });

        $('#openrouter_providers_text').on('change', function () {
            const selectedProviders = $(this).val();

            // Not a multiple select?
            if (!Array.isArray(selectedProviders)) {
                return;
            }

            textgenerationwebui_settings.openrouter_providers = selectedProviders;

            updateModelProvidersWarning('#openrouter_providers_text');
            saveSettingsDebounced();
        });

        $('#openrouter_allow_fallbacks_textgenerationwebui').on('input', function () {
            updateModelProvidersWarning('#openrouter_providers_text');
        });

        $('#openrouter_quantizations_text').on('change', function () {
            const selectedQuantizations = $(this).val();

            // Not a multiple select?
            if (!Array.isArray(selectedQuantizations)) {
                return;
            }

            textgenerationwebui_settings.openrouter_quantizations = selectedQuantizations;

            saveSettingsDebounced();
        });

        $('#api_button_textgenerationwebui').on('click', async function (e) {
            if (isConnectionValidationSuspended()) return;

            try {
                await readSecretState();
                for (const [id, secret] of getTextGenApiKeyInputs()) {
                    // Lazy drawers may omit inputs for unmounted or inactive API forms.
                    const rawValue = $(`#${id}`).val();
                    const keyValue = typeof rawValue === 'string' ? rawValue.trim() : '';
                    if (keyValue.length) {
                        await writeSecret(secret, keyValue);
                    }
                }

                validateTextGenUrl();
                startStatusLoading();
                saveSettingsDebounced();
                await getStatusTextgen();
            } catch (error) {
                toastr.error(toUserFacingErrorText(error));
                resultCheckStatus();
            }
        });

        syncTextGenRmApiDom();
    });
}

/**
 * Hides and shows preset samplers from the left panel.
 * @param {string?} apiType API Type selected in API Connections - Currently selected one by default
 * @returns void
 */
function showSamplerControls(apiType = null) {
    $('#textgenerationwebui_api-settings [data-tg-samplers], #textgenerationwebui_api [data-tg-samplers]').each(function(idx, elem) {
        const typeSpecificControlled = $(elem).data('tg-type') !== undefined;

        if (!typeSpecificControlled) $(this).show();
    });

    showTypeSpecificControls(apiType ?? textgenerationwebui_settings.type);

    const prioritizeManualSamplerSelect = isSamplerManualPriorityEnabled(apiType ?? textgenerationwebui_settings.type);
    const samplersActivatedManually = getActiveManualApiSamplers(apiType ?? textgenerationwebui_settings.type);

    if (!samplersActivatedManually?.length || !prioritizeManualSamplerSelect) return;

    $('#textgenerationwebui_api-settings [data-tg-samplers], #textgenerationwebui_api [data-tg-samplers]').each(function() {
        const tgSamplers = $(this).attr('data-tg-samplers').split(',').map(x => x.trim()).filter(str => str !== '');

        for (const tgSampler of tgSamplers) {
            if (samplersActivatedManually.includes(tgSampler)) {
                $(this).show();
                return;
            } else {
                $(this).hide();
            }
        }
    });
}

function showTypeSpecificControls(apiType) {
    $('[data-tg-type]').each(function () {
        const mode = String($(this).attr('data-tg-type-mode') ?? '').toLowerCase().trim();
        const tgTypes = $(this).attr('data-tg-type').split(',').map(x => x.trim());

        if (mode === 'except') {
            $(this)[tgTypes.includes(apiType) ? 'hide' : 'show']();
            return;
        }

        for (const tgType of tgTypes) {
            if (tgType === apiType || tgType == 'all') {
                $(this).show();
                return;
            } else {
                $(this).hide();
            }
        }
    });
}

/**
 * Inserts missing items from the source array into the target array.
 * @param {any[]} source - Source array
 * @param {any[]} target - Target array
 * @returns {void}
 */
function insertMissingArrayItems(source, target) {
    if (source === target || !Array.isArray(source) || !Array.isArray(target)) {
        return;
    }

    for (const item of source) {
        if (!target.includes(item)) {
            const index = source.indexOf(item);
            target.splice(index, 0, item);
        }
    }
}

function setSettingByName(setting, value, adjustments) {
    if ('extensions' === setting) {
        value = value || {};
        textgenerationwebui_settings.extensions = value;
        return;
    }

    if ('json_schema' === setting) {
        textgenerationwebui_settings.json_schema = value ?? null;
        $('#tabby_json_schema').val(value ? JSON.stringify(textgenerationwebui_settings.json_schema, null, 2) : '');
        return;
    }

    if (value === null || value === undefined) {
        return;
    }

    const orderCfg = SAMPLER_ORDER_CONFIGS[setting];
    if (orderCfg) {
        value = Array.isArray(value) ? value : orderCfg.defaults;
        if (orderCfg.insertMissing) {
            insertMissingArrayItems(orderCfg.defaults, value);
        }
        sortSamplerItemsByOrder(setting, value);
        textgenerationwebui_settings[setting] = value;
        return;
    }

    if ('logit_bias' === setting) {
        textgenerationwebui_settings.logit_bias = Array.isArray(value) ? value : [];
        return;
    }

    const isCheckbox = $(`#${setting}_textgenerationwebui`).attr('type') == 'checkbox';
    const isText = $(`#${setting}_textgenerationwebui`).attr('type') == 'text' || $(`#${setting}_textgenerationwebui`).is('textarea');
    if (isCheckbox) {
        const val = Boolean(value);
        $(`#${setting}_textgenerationwebui`).prop('checked', val);

        if ('send_banned_tokens' === setting) {
            $(`#${setting}_textgenerationwebui`).trigger('change');
        }
    }
    else if (isText) {
        $(`#${setting}_textgenerationwebui`).val(value);
    }
    else {
        restoreNumericInput(document.getElementById(`${setting}_textgenerationwebui`), value, adjustments, t`Text Completion`);
        return;
    }

    $(`#${setting}_textgenerationwebui`).trigger('input');
}

/**
 * Sends a streaming request for textgenerationwebui.
 * @param {object} generate_data
 * @param {AbortSignal} signal
 * @returns {Promise<(function(): AsyncGenerator<{swipes: [], text: string, toolCalls: [], logprobs: {token: string, topLogprobs: Candidate[]}|null}, void, *>)|*>}
 * @throws {Error} - If the response status is not OK, or from within the generator
 */
export async function generateTextGenWithStreaming(generate_data, signal) {
    generate_data.stream = true;

    const response = await generateTextCompletion(generate_data, { signal });

    if (!response.ok) {
        tryParseStreamingError(response, await response.text());
        throw new Error(`Got response status ${response.status}`);
    }

    const eventStream = getEventSourceStream();
    response.body.pipeThrough(eventStream);
    const reader = eventStream.readable.getReader();

    return async function* streamData() {
        let text = '';
        /** @type {import('./logprobs.js').TokenLogprobs | null} */
        let logprobs = null;
        const swipes = [];
        const toolCalls = [];
        const state = { reasoning: '', usage: {} };
        while (true) {
            const { done, value } = await reader.read();
            if (done) return;
            if (value.data === '[DONE]') return;

            tryParseStreamingError(response, value.data);

            let data = JSON.parse(value.data);

            if (data?.choices?.[0]?.index > 0) {
                const swipeIndex = data.choices[0].index - 1;
                swipes[swipeIndex] = (swipes[swipeIndex] || '') + data.choices[0].text;
            } else if (data?.index > 0) {
                // llama.cpp streaming swipe
                const swipeIndex = data.index - 1;
                swipes[swipeIndex] = (swipes[swipeIndex] || '') + data.content;
            } else {
                const newText = data?.choices?.[0]?.text || data?.content || '';
                text += newText;
                logprobs = parseTextgenLogprobs(newText, data.choices?.[0]?.logprobs || data?.completion_probabilities);
                state.reasoning += data?.choices?.[0]?.reasoning ?? data?.choices?.[0]?.thinking ?? '';
                Object.assign(state.usage, data?.timings, data?.usage);
            }

            yield { text, swipes, logprobs, toolCalls, state };
        }
    };
}

/**
 * parseTextgenLogprobs converts a logprobs object returned from a textgen API
 * for a single token into a TokenLogprobs object used by the Token
 * Probabilities feature.
 * @param {string} token - the text of the token that the logprobs are for
 * @param {Object} logprobs - logprobs object returned from the API
 * @returns {import('./logprobs.js').TokenLogprobs | null} - converted logprobs
 */
export function parseTextgenLogprobs(token, logprobs) {
    if (!logprobs) {
        return null;
    }

    switch (textgenerationwebui_settings.type) {
        case KOBOLDCPP:
        case TABBY:
        case VLLM:
        case APHRODITE:
        case MANCER:
        case INFERMATICAI:
        case OOBA: {
            /** @type {Record<string, number>[]} */
            const topLogprobs = logprobs.top_logprobs;
            if (!topLogprobs?.length) {
                return null;
            }
            const candidates = Object.entries(topLogprobs[0]);
            return { token, topLogprobs: candidates };
        }
        case LLAMACPP: {
            if (!logprobs?.length) {
                return null;
            }

            // 3 cases:
            // 1. Before commit 6c5bc06, "probs" key with "tok_str"/"prob", and probs are [0, 1] so use them directly.
            // 2. After commit 6c5bc06 but before commit 89d604f broke logprobs (they all return the first token's logprobs)
            //    We don't know the llama.cpp version so we can't do much about this.
            // 3. After commit 89d604f uses OpenAI-compatible format with "completion_probabilities" and "token"/"logprob" keys.
            //    Note that it is also the *actual* logprob (negative number), so we need to convert to [0, 1].
            if (logprobs?.[0]?.probs) {
                const candidates = logprobs?.[0]?.probs?.map(x => [x.tok_str, x.prob]);
                if (!candidates) {
                    return null;
                }
                return { token, topLogprobs: candidates };
            } else if (logprobs?.[0].top_logprobs) {
                const candidates = logprobs?.[0]?.top_logprobs?.map(x => [x.token, Math.exp(x.logprob)]);
                if (!candidates) {
                    return null;
                }
                return { token, topLogprobs: candidates };
            }
            return null;
        }
        default:
            return null;
    }
}

export function parseTabbyLogprobs(data) {
    const text = data?.choices?.[0]?.text;
    const offsets = data?.choices?.[0]?.logprobs?.text_offset;

    if (!text || !offsets) {
        return null;
    }

    // Convert string offsets list to tokens
    const tokens = offsets?.map((offset, index) => {
        const nextOffset = offsets[index + 1] || text.length;
        return text.substring(offset, nextOffset);
    });

    const topLogprobs = data?.choices?.[0]?.logprobs?.top_logprobs?.map(x => ({ top_logprobs: [x] }));
    return tokens?.map((token, index) => parseTextgenLogprobs(token, topLogprobs[index])) || null;
}

/**
 * Parses errors in streaming responses and displays them in toastr.
 * @param {Response} response - Response from the server.
 * @param {string} decoded - Decoded response body.
 * @returns {void} Nothing.
 * @throws {Error} If the response contains an error message, throws Error with the message.
 */
function tryParseStreamingError(response, decoded) {
    let data = {};

    try {
        data = JSON.parse(decoded);
    } catch {
        // No JSON. Do nothing.
    }

    const message = data?.error?.message || data?.error || data?.message || data?.detail;

    if (message) {
        toastr.error(message, 'Text Completion API');
        throw new Error(message);
    }
}

/**
 * Converts a string of comma-separated integers to an array of integers.
 * @param {string} string Input string
 * @returns {number[]} Array of integers
 */
function toIntArray(string) {
    if (!string) {
        return [];
    }

    return string.split(',').map(x => parseInt(x)).filter(x => !isNaN(x));
}

/**
 * Gets the text generation model specified by the given text completion settings
 * @param {TextCompletionSettings} settings Text completion settings to use
 * @returns {string} model name
 */
export function getTextGenModel(settings = null) {
    settings = settings ?? textgenerationwebui_settings;
    if (settings.type === OLLAMA) {
        if (!settings.ollama_model) {
            toastr.error(t`No Ollama model selected.`, 'Text Completion API');
            throw new Error('No Ollama model selected');
        }
        return settings.ollama_model;
    }
    if (settings.type === HUGGINGFACE) {
        return 'tgi';
    }
    const entry = TEXTGEN_MODEL_SETTING_KEYS[settings.type];
    if (!entry) {
        return undefined;
    }
    const model = settings[entry.key];
    return entry.optional ? (model || undefined) : model;
}

export function isJsonSchemaSupported() {
    return [TABBY, LLAMACPP].includes(textgenerationwebui_settings.type) && main_api === 'textgenerationwebui';
}

/**
 * Returns whether dynamic temperature is supported by the given text completion settings
 * @param {TextCompletionSettings} settings Text completion settings to use
 * @returns {boolean} Whether dynamic temperature supported
 */
function isDynamicTemperatureSupported(settings = null) {
    settings = settings ?? textgenerationwebui_settings;
    const dynatempTypes = document.getElementById('dynatemp_block_ooba')?.dataset?.tgType;
    return settings.dynatemp && (dynatempTypes ? dynatempTypes.includes(settings.type) : DYNATEMP_SUPPORTED_TYPES.includes(settings.type));
}

/**
 * Gets the number of logprobs to request based on the selected type.
 * @param {string} type If it's set, ignores active type
 * @returns {number} Number of logprobs to request
 */
export function getLogprobsNumber(type = null) {
    const selectedType = type ?? textgenerationwebui_settings.type;
    if (selectedType === VLLM || selectedType === INFERMATICAI) {
        return 5;
    }

    return 10;
}

/**
 * Replaces {{macro}} in a comma-separated or serialized JSON array string.
 * @param {string} str Input string
 * @returns {string} Output string
 */
export function replaceMacrosInList(str) {
    if (!str || typeof str !== 'string') {
        return str;
    }

    try {
        const array = JSON.parse(str);
        if (!Array.isArray(array)) {
            throw new Error('Not an array');
        }
        for (let i = 0; i < array.length; i++) {
            array[i] = substituteParams(array[i]);
        }
        return JSON.stringify(array);
    } catch {
        const array = str.split(',');
        for (let i = 0; i < array.length; i++) {
            array[i] = substituteParams(array[i]);
        }
        return array.join(',');
    }
}

/**
 * Build the generation parameter object for an text completion request
 * @param {TextCompletionSettings} settings Text completion settings to use
 * @param {string} model Model to use
 * @param {string} finalPrompt The final prompt to send
 * @param {number} maxTokens Max allowed generation tokens
 * @param {boolean} isImpersonate Whether this is for an impersonation
 * @param {boolean} isContinue Whether this is for a continue
 * @param {object} cfgValues Additional parameters (guidanceScale, negativePrompt)
 * @param {string} type Request type (impersonate, quiet, continue, etc)
 * @param {{ stopStrings?: string[] | null, customTokenBans?: TokenBanResult | null, logitBias?: object | null }} [options] Optional pre-compiled request overrides
 * @returns {object} Final generation parameters object appropriate for the text completion source
 */
export function createTextGenGenerationData(settings, model, finalPrompt = null, maxTokens = null, isImpersonate = false, isContinue = false, cfgValues = null, type = 'quiet', { stopStrings = null, customTokenBans = null, logitBias = null } = {}) {
    settings = settings ?? textgenerationwebui_settings;
    model = model ?? getTextGenModel(settings);

    const canMultiSwipe = !isContinue && !isImpersonate && type !== 'quiet';
    const dynatemp = isDynamicTemperatureSupported(settings);
    const { banned_tokens, banned_strings } = customTokenBans ?? getCustomTokenBans(settings);
    const resolvedStopStrings = Array.isArray(stopStrings) ? stopStrings : getStoppingStrings(isImpersonate, isContinue);
    const jsonSchema = isObject(settings.json_schema)
        ? settings.json_schema_allow_empty
            ? settings.json_schema
            : Object.keys(settings.json_schema).length > 0 ? settings.json_schema : undefined
        : undefined;

    let params = {
        'type': type,
        'prompt': finalPrompt,
        'model': model,
        'max_new_tokens': maxTokens,
        'max_tokens': maxTokens,
        'logprobs': power_user.request_token_probabilities ? getLogprobsNumber(settings.type) : undefined,
        'temperature': dynatemp ? (settings.min_temp + settings.max_temp) / 2 : settings.temp,
        'top_p': settings.top_p,
        'typical_p': settings.typical_p,
        'typical': settings.typical_p,
        'sampler_seed': settings.seed >= 0 ? settings.seed : undefined,
        'min_p': settings.min_p,
        'repetition_penalty': settings.rep_pen,
        'frequency_penalty': settings.freq_pen,
        'presence_penalty': settings.presence_pen,
        'top_k': settings.top_k,
        'skew': settings.skew,
        'min_length': settings.type === OOBA ? settings.min_length : undefined,
        'minimum_message_content_tokens': settings.type === DREAMGEN ? settings.min_length : undefined,
        'min_tokens': settings.min_length,
        'num_beams': settings.type === OOBA ? settings.num_beams : undefined,
        'length_penalty': settings.type === OOBA ? settings.length_penalty : undefined,
        'early_stopping': settings.type === OOBA ? settings.early_stopping : undefined,
        'add_bos_token': settings.add_bos_token,
        'dynamic_temperature': dynatemp ? true : undefined,
        'dynatemp_low': dynatemp ? settings.min_temp : undefined,
        'dynatemp_high': dynatemp ? settings.max_temp : undefined,
        'dynatemp_range': dynatemp ? (settings.max_temp - settings.min_temp) / 2 : undefined,
        'dynatemp_exponent': dynatemp ? settings.dynatemp_exponent : undefined,
        'smoothing_factor': settings.smoothing_factor,
        'smoothing_curve': settings.smoothing_curve,
        'dry_allowed_length': settings.dry_allowed_length,
        'dry_multiplier': settings.dry_multiplier,
        'dry_base': settings.dry_base,
        'dry_sequence_breakers': replaceMacrosInList(settings.dry_sequence_breakers),
        'dry_penalty_last_n': settings.dry_penalty_last_n,
        'max_tokens_second': settings.max_tokens_second,
        'sampler_priority': settings.type === OOBA ? settings.sampler_priority : undefined,
        'samplers': settings.type === LLAMACPP ? settings.samplers : undefined,
        'stopping_strings': resolvedStopStrings,
        'stop': resolvedStopStrings,
        'truncation_length': max_context,
        'ban_eos_token': settings.ban_eos_token,
        'skip_special_tokens': settings.skip_special_tokens,
        'include_reasoning': settings.include_reasoning,
        'top_a': settings.top_a,
        'tfs': settings.tfs,
        'epsilon_cutoff': [OOBA, MANCER].includes(settings.type) ? settings.epsilon_cutoff : undefined,
        'eta_cutoff': [OOBA, MANCER].includes(settings.type) ? settings.eta_cutoff : undefined,
        'mirostat_mode': settings.mirostat_mode,
        'mirostat_tau': settings.mirostat_tau,
        'mirostat_eta': settings.mirostat_eta,
        'custom_token_bans': [APHRODITE, MANCER].includes(settings.type) ?
            toIntArray(banned_tokens) :
            banned_tokens,
        'banned_strings': banned_strings,
        'api_type': settings.type,
        'api_server': getTextGenServer(settings.type),
        'sampler_order': settings.type === textgen_types.KOBOLDCPP ? settings.sampler_order : undefined,
        'xtc_threshold': settings.xtc_threshold,
        'xtc_probability': settings.xtc_probability,
        'nsigma': settings.nsigma,
        'top_n_sigma': settings.nsigma,
        'min_keep': settings.min_keep,
        'adaptive_target': settings.adaptive_target,
        'adaptive_decay': settings.adaptive_decay,
        parseSequenceBreakers: function () {
            try {
                return JSON.parse(this.dry_sequence_breakers);
            } catch {
                if (typeof this.dry_sequence_breakers === 'string') {
                    return this.dry_sequence_breakers.split(',');
                }
                return undefined;
            }
        },
    };
    const nonAphroditeParams = {
        'rep_pen': settings.rep_pen,
        'rep_pen_range': settings.rep_pen_range,
        'repetition_decay': settings.type === TABBY ? settings.rep_pen_decay : undefined,
        'repetition_penalty_range': settings.rep_pen_range,
        'encoder_repetition_penalty': settings.type === OOBA ? settings.encoder_rep_pen : undefined,
        'no_repeat_ngram_size': settings.type === OOBA ? settings.no_repeat_ngram_size : undefined,
        'penalty_alpha': settings.type === OOBA ? settings.penalty_alpha : undefined,
        'temperature_last': (settings.type === OOBA || settings.type === APHRODITE || settings.type == TABBY) ? settings.temperature_last : undefined,
        'speculative_ngram': settings.type === TABBY ? settings.speculative_ngram : undefined,
        'do_sample': settings.type === OOBA ? settings.do_sample : undefined,
        'seed': settings.seed >= 0 ? settings.seed : undefined,
        'guidance_scale': cfgValues?.guidanceScale?.value ?? settings.guidance_scale ?? 1,
        'negative_prompt': cfgValues?.negativePrompt ?? substituteParams(settings.negative_prompt) ?? '',
        'grammar_string': settings.grammar_string || undefined,
        'json_schema': [TABBY, LLAMACPP].includes(settings.type) ? jsonSchema : undefined,
        // llama.cpp aliases. In case someone wants to use LM Studio as Text Completion API
        'repeat_penalty': settings.rep_pen,
        'repeat_last_n': settings.rep_pen_range,
        'n_predict': maxTokens,
        'num_predict': maxTokens,
        'num_ctx': max_context,
        'mirostat': settings.mirostat_mode,
        'ignore_eos': settings.ban_eos_token,
        'n_probs': power_user.request_token_probabilities ? 10 : undefined,
        'rep_pen_slope': settings.rep_pen_slope,
    };
    const vllmParams = {
        'n': canMultiSwipe ? settings.n : 1,
        'ignore_eos': settings.ignore_eos_token,
        'spaces_between_special_tokens': settings.spaces_between_special_tokens,
        'seed': settings.seed >= 0 ? settings.seed : undefined,
    };
    const aphroditeParams = {
        'n': canMultiSwipe ? settings.n : 1,
        'frequency_penalty': settings.freq_pen,
        'presence_penalty': settings.presence_pen,
        'repetition_penalty': settings.rep_pen,
        'seed': settings.seed >= 0 ? settings.seed : undefined,
        'stop': resolvedStopStrings,
        'temperature': dynatemp ? (settings.min_temp + settings.max_temp) / 2 : settings.temp,
        'temperature_last': settings.temperature_last,
        'top_p': settings.top_p,
        'top_k': settings.top_k,
        'top_a': settings.top_a,
        'min_p': settings.min_p,
        'tfs': settings.tfs,
        'eta_cutoff': settings.eta_cutoff,
        'epsilon_cutoff': settings.epsilon_cutoff,
        'typical_p': settings.typical_p,
        'smoothing_factor': settings.smoothing_factor,
        'smoothing_curve': settings.smoothing_curve,
        'ignore_eos': settings.ignore_eos_token,
        'min_tokens': settings.min_length,
        'skip_special_tokens': settings.skip_special_tokens,
        'spaces_between_special_tokens': settings.spaces_between_special_tokens,
        'guided_grammar': settings.grammar_string || undefined,
        'guided_json': jsonSchema || undefined,
        'early_stopping': false, // hacks
        'include_stop_str_in_output': false,
        'dynatemp_min': dynatemp ? settings.min_temp : undefined,
        'dynatemp_max': dynatemp ? settings.max_temp : undefined,
        'dynatemp_exponent': dynatemp ? settings.dynatemp_exponent : undefined,
        'xtc_threshold': settings.xtc_threshold,
        'xtc_probability': settings.xtc_probability,
        'nsigma': settings.nsigma,
        'custom_token_bans': toIntArray(banned_tokens),
        'no_repeat_ngram_size': settings.no_repeat_ngram_size,
        'sampler_priority': settings.type === APHRODITE && !arraysEqual(
            settings.samplers_priorities,
            APHRODITE_DEFAULT_ORDER)
            ? settings.samplers_priorities
            : undefined,
    };

    if (settings.type === OPENROUTER) {
        params.provider = settings.openrouter_providers;
        params.quantizations = settings.openrouter_quantizations;
        params.allow_fallbacks = settings.openrouter_allow_fallbacks;
    }

    if (settings.type === KOBOLDCPP) {
        params.grammar = settings.grammar_string || undefined;
        params.trim_stop = true;
    }

    if (settings.type === HUGGINGFACE) {
        params.top_p = Math.min(Math.max(Number(params.top_p), 0.0), 0.999);
        params.stop = Array.isArray(params.stop) ? params.stop.slice(0, 4) : [];
        nonAphroditeParams.seed = settings.seed >= 0 ? settings.seed : Math.floor(Math.random() * Math.pow(2, 32));
    }

    if (settings.type === MANCER) {
        params.n = canMultiSwipe ? settings.n : 1;
        params.epsilon_cutoff /= 1000;
        params.eta_cutoff /= 1000;
        params.dynatemp_mode = params.dynamic_temperature ? 1 : 0;
        params.dynatemp_min = params.dynatemp_low;
        params.dynatemp_max = params.dynatemp_high;
        delete params.dynatemp_low;
        delete params.dynatemp_high;
        params.dry_sequence_breakers = params.parseSequenceBreakers();
    }

    if (settings.type === TABBY || settings.type === LLAMACPP) {
        params.n = canMultiSwipe ? settings.n : 1;
    }

    switch (settings.type) {
        case VLLM:
        case INFERMATICAI:
            params = Object.assign(params, vllmParams);
            break;

        case APHRODITE:
            // set params to aphroditeParams
            params = Object.assign(params, aphroditeParams);
            break;

        default:
            params = Object.assign(params, nonAphroditeParams);
            break;
    }

    if (Array.isArray(settings.logit_bias) && settings.logit_bias.length) {
        const useSharedBiasCache = settings === textgenerationwebui_settings;
        // Synchronous compatibility calls cannot tokenize text entries, so they must never
        // populate the shared BIAS_CACHE with partial raw-ID-only results.
        const resolvedLogitBias = logitBias ?? (useSharedBiasCache ? BIAS_CACHE.get(BIAS_KEY) : undefined) ?? calculateLogitBias(settings);
        params.logit_bias = resolvedLogitBias;
    }

    if (settings.type === LLAMACPP || settings.type === OLLAMA) {
        // Convert bias and token bans to array of arrays
        const logitBiasArray = (params.logit_bias && typeof params.logit_bias === 'object' && Object.keys(params.logit_bias).length > 0)
            ? Object.entries(params.logit_bias).map(([key, value]) => [Number(key), value])
            : [];
        const tokenBans = toIntArray(banned_tokens);
        logitBiasArray.push(...tokenBans.map(x => [Number(x), false]));
        const sequenceBreakers = params.parseSequenceBreakers();
        const llamaCppParams = {
            'logit_bias': logitBiasArray,
            // Conflicts with ooba's grammar_string
            'grammar': settings.grammar_string,
            'cache_prompt': true,
            'dry_sequence_breakers': sequenceBreakers,
        };
        params = Object.assign(params, llamaCppParams);
        if (!Array.isArray(sequenceBreakers) || sequenceBreakers.length === 0) {
            delete params.dry_sequence_breakers;
        }
    }

    // Grammar conflicts with with json_schema
    if ([LLAMACPP, APHRODITE].includes(settings.type)) {
        if (jsonSchema) {
            delete params.grammar_string;
            delete params.grammar;
            delete params.guided_grammar;
        } else {
            delete params.json_schema;
            delete params.guided_json;
        }
    }
    return params;
}

/**
 * Build the generation parameter object for a text completion request asynchronously,
 * resolving custom token bans and logit bias through async tokenizer IPC.
 * @param {TextCompletionSettings} settings Text completion settings to use
 * @param {string} model Model to use
 * @param {string} finalPrompt The final prompt to send
 * @param {number} maxTokens Max allowed generation tokens
 * @param {boolean} isImpersonate Whether this is for an impersonation
 * @param {boolean} isContinue Whether this is for a continue
 * @param {object} cfgValues Additional parameters (guidanceScale, negativePrompt)
 * @param {string} type Request type (impersonate, quiet, continue, etc)
 * @param {{ stopStrings?: string[] | null, customTokenBans?: TokenBanResult | null, logitBias?: object | null }} [options] Optional pre-compiled request overrides
 * @returns {Promise<object>} Final generation parameters object appropriate for the text completion source
 */
export async function createTextGenGenerationDataAsync(settings, model, finalPrompt = null, maxTokens = null, isImpersonate = false, isContinue = false, cfgValues = null, type = 'quiet', options = {}) {
    settings = settings ?? textgenerationwebui_settings;
    const customTokenBans = options.customTokenBans ?? await getCustomTokenBansAsync(settings);
    let logitBias = options.logitBias ?? null;
    if (logitBias == null && Array.isArray(settings.logit_bias) && settings.logit_bias.length) {
        const useSharedBiasCache = settings === textgenerationwebui_settings;
        const cachedBias = useSharedBiasCache ? BIAS_CACHE.get(BIAS_KEY) : undefined;
        if (cachedBias) {
            logitBias = cachedBias;
        } else {
            logitBias = await calculateLogitBiasAsync(settings);
            if (useSharedBiasCache && Object.keys(logitBias).length > 0) {
                BIAS_CACHE.set(BIAS_KEY, logitBias);
            }
        }
    }
    return createTextGenGenerationData(settings, model, finalPrompt, maxTokens, isImpersonate, isContinue, cfgValues, type, {
        ...options,
        customTokenBans,
        logitBias,
    });
}

export async function getTextGenGenerationData(finalPrompt, maxTokens, isImpersonate, isContinue, cfgValues, type, options = {}) {
    const model = getTextGenModel(textgenerationwebui_settings);
    const params = await createTextGenGenerationDataAsync(textgenerationwebui_settings, model, finalPrompt, maxTokens, isImpersonate, isContinue, cfgValues, type, options);
    await eventSource.emit(event_types.TEXT_COMPLETION_SETTINGS_READY, params);
    return params;
}
