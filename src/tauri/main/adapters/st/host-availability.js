// @ts-check

import { eventSource, event_types } from '../../../../scripts/events.js';
import { getActiveIosPolicyCapabilities } from '../../../../scripts/tauritavern/ios-policy.js';
import { translateSillyTavern } from './sillytavern-i18n.js';
import { isDrawerHydrated, onDrawerHydrated } from '../../services/drawer-runtime/drawer-hydrator.js';

/**
 * @typedef {object} HostAvailability
 * @property {(keys: unknown) => void} install
 * @property {(value: unknown) => boolean} isAvailable
 * @property {(value: string) => string} resolve
 */

/**
 * @param {object} options
 * @param {string} options.selectId
 * @param {(value: string) => string} options.keyOf
 * @param {string} options.noticeKey
 * @param {string} options.notice
 * @returns {HostAvailability}
 */
function createHostAvailability({ selectId, keyOf, noticeKey, notice }) {
    /** @type {'all' | [string, ...string[]] | null} */
    let availableKeys = null;
    /** @type {Map<string, string>} */
    const removedLabels = new Map();

    /** @returns {'all' | [string, ...string[]]} */
    function mustGetAvailableKeys() {
        if (availableKeys === null) {
            throw new Error(`HostAvailability(#${selectId}): host keys are not installed`);
        }
        return availableKeys;
    }

    /** @param {unknown} value */
    function isAvailable(value) {
        const keys = mustGetAvailableKeys();
        return typeof value === 'string' && (keys === 'all' || keys.includes(keyOf(value.trim())));
    }

    /** @param {string} value */
    function resolve(value) {
        if (isAvailable(value)) {
            return value;
        }

        /** @type {any} */ (window).toastr.warning(
            translateSillyTavern(noticeKey, notice),
            removedLabels.get(value) ?? value,
        );
        // Only a key list can leave a value unavailable.
        return /** @type {[string, ...string[]]} */ (availableKeys)[0];
    }

    /** @param {unknown} keys */
    function install(keys) {
        if (availableKeys !== null) {
            throw new Error(`HostAvailability(#${selectId}): already installed`);
        }
        if (keys !== 'all' && !isNonEmptyKeyList(keys)) {
            throw new Error(`HostAvailability(#${selectId}): unsupported key list ${JSON.stringify(keys)}`);
        }
        availableKeys = keys;

        onDrawerHydrated('rm_api_block', () => {
            const select = document.getElementById(selectId);
            if (!(select instanceof HTMLSelectElement)) {
                throw new Error(`HostAvailability(#${selectId}): <select> not found`);
            }
            for (const option of Array.from(select.options)) {
                if (!isAvailable(option.value)) {
                    removedLabels.set(option.value, option.text);
                    option.remove();
                }
            }
        });
    }

    return { install, isAvailable, resolve };
}

/**
 * @param {unknown} keys
 * @returns {keys is [string, ...string[]]}
 */
function isNonEmptyKeyList(keys) {
    return Array.isArray(keys) && keys.length > 0 && keys.every(key => typeof key === 'string');
}

export const chatCompletionSources = createHostAvailability({
    selectId: 'chat_completion_source',
    keyOf: value => value.startsWith('custom_') ? 'custom' : value,
    noticeKey: 'tauritavern_chat_completion_source_unavailable',
    notice: 'This source is not available. Another source has been selected.',
});

export const textCompletionTypes = createHostAvailability({
    selectId: 'textgen_type',
    keyOf: value => value,
    noticeKey: 'tauritavern_text_completion_type_unavailable',
    notice: 'This API type is not available. Another API type has been selected.',
});

const CHAT_COMPLETION_API = 'openai';
const TEXT_COMPLETION_API = 'textgenerationwebui';
const HORDE_API = 'koboldhorde';
/** @type {Record<string, string>} */
const REMOVED_MAIN_API_LABELS = {
    novel: 'NovelAI',
    kobold: 'KoboldAI',
    textgenerationwebui: 'Text Completion',
    koboldhorde: 'KoboldAI Horde',
};

let mainApiParkingInstalled = false;
/** @type {DocumentFragment | null} */
let parkedMainApiOptions = null;

/**
 * The main APIs the host implements; iOS policy can turn text completion and the Horde off.
 * @returns {Set<string>}
 */
function getAvailableMainApis() {
    const available = new Set([CHAT_COMPLETION_API, TEXT_COMPLETION_API, HORDE_API]);
    const capabilities = getActiveIosPolicyCapabilities();
    if (capabilities?.llm?.text_completions?.enabled === false) {
        available.delete(TEXT_COMPLETION_API);
    }
    if (capabilities?.ai?.horde === false) {
        available.delete(HORDE_API);
    }
    return available;
}

/** @param {Set<string>} available */
function parkUnavailableMainApiOptions(available) {
    if (!isDrawerHydrated('rm_api_block')) {
        return;
    }
    const select = document.getElementById('main_api');
    if (!(select instanceof HTMLSelectElement)) {
        throw new Error('MainApiOptionParking: #main_api <select> not found');
    }
    parkedMainApiOptions ??= document.createDocumentFragment();
    for (const option of Array.from(select.options)) {
        if (!available.has(option.value.trim())) {
            parkedMainApiOptions.appendChild(option);
        }
    }
}

/** @param {{ main_api?: unknown }} settings */
function selectAvailableMainApi(settings) {
    const available = syncMainApiOptionParking();
    const saved = typeof settings.main_api === 'string' ? settings.main_api.trim() : '';
    if (saved && available.has(saved)) {
        return;
    }

    settings.main_api = CHAT_COMPLETION_API;
    if (saved) {
        const option = parkedMainApiOptions?.querySelector(`option[value="${CSS.escape(saved)}"]`);
        const label = option?.textContent?.trim() || REMOVED_MAIN_API_LABELS[saved] || saved;
        /** @type {any} */ (window).toastr.warning(
            translateSillyTavern(
                'tauritavern_main_api_unavailable',
                'This API is not available. Switched to Chat Completion.',
            ),
            label,
        );
    }
}

/** @param {unknown} api @returns {boolean} */
export function isMainApiAvailable(api) {
    return typeof api === 'string' && getAvailableMainApis().has(api.trim());
}

export function syncMainApiOptionParking() {
    const available = getAvailableMainApis();
    parkUnavailableMainApiOptions(available);
    return available;
}

export function installMainApiOptionParking() {
    if (mainApiParkingInstalled) {
        return;
    }
    mainApiParkingInstalled = true;

    eventSource.on(event_types.SETTINGS_LOADED_BEFORE, selectAvailableMainApi);
    onDrawerHydrated('rm_api_block', () => {
        parkUnavailableMainApiOptions(getAvailableMainApis());
    });
    syncMainApiOptionParking();
}
