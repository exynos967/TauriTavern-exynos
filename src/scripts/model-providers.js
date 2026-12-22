import { isMobile } from './RossAscends-mods.js';
import { t } from './i18n.js';
import { getNanoGptModelProviders, getOpenRouterModelProviders, getOpenRouterProviders } from '../tauri-bridge.js';
import { onDrawerHydrated } from '../tauri/main/services/drawer-runtime/drawer-hydrator.js';

/**
 * @typedef {object} ModelProvider
 * @property {string} id
 * @property {string} label
 */

/**
 * @typedef {object} ProviderChoice
 * @property {boolean} selectable
 * @property {ModelProvider[]} providers
 */

/**
 * @param {string} model
 * @returns {Promise<ProviderChoice>}
 */
async function getOpenRouterProviderChoice(model) {
    // The website setting has no model-specific provider list.
    const providers = model.includes('/') ? await getOpenRouterModelProviders(model) : await getOpenRouterProviders();
    return { selectable: true, providers };
}

/**
 * @param {string} model
 * @returns {Promise<ProviderChoice>}
 */
async function getNanoGptProviderChoice(model) {
    const { supportsProviderSelection, providers } = await getNanoGptModelProviders(model);
    return { selectable: supportsProviderSelection, providers };
}

/**
 * @type {Readonly<Record<string, { getChoice: (model: string) => Promise<ProviderChoice>, warning: string, fallbacks?: string }>>}
 */
const MODEL_PROVIDER_SELECTS = Object.freeze({
    '#openrouter_providers_chat': {
        getChoice: getOpenRouterProviderChoice,
        warning: '#openrouter_provider_warning_chat',
        fallbacks: '#openrouter_allow_fallbacks',
    },
    '#nanogpt_provider': {
        getChoice: getNanoGptProviderChoice,
        warning: '#nanogpt_provider_warning',
    },
});

/**
 * null means availability is unknown; an empty list is a successful lookup.
 * @type {Map<string, { providers: ModelProvider[] | null }>}
 */
const modelProviderLookups = new Map();

/**
 * @param {string} selector
 * @returns {JQuery<HTMLOptionElement>}
 */
function providerOptions(selector) {
    return $(selector).find('option').filter((_, option) => option.value !== '');
}

/**
 * @param {string} selector
 * @returns {string[]}
 */
function getSelectedModelProviders(selector) {
    return providerOptions(selector).get().filter(option => option.selected).map(option => option.value);
}

/**
 * An earlier lookup must not reset the newly applied selection.
 * @param {string} selector
 * @param {string[]} selected An empty id means Auto for NanoGPT.
 */
export function applySavedModelProviders(selector, selected) {
    modelProviderLookups.delete(selector);
    renderModelProviders(selector, selected);
}

/**
 * Rendering preserves saved priority and unavailable selections without writing settings.
 * @param {string} selector
 * @param {string[]} selected
 */
function renderModelProviders(selector, selected) {
    const saved = selected.filter(Boolean);
    const providers = modelProviderLookups.get(selector)?.providers ?? null;
    const labels = new Map(providers?.map(provider => [provider.id, provider.label]));
    const savedOptions = saved.map(id => {
        const label = labels.get(id) ?? id;
        const text = providers === null || labels.has(id) ? label : t`${label} (not offered for this model)`;
        return new Option(text, id, true, true);
    });
    const otherOptions = (providers ?? [])
        .filter(provider => !saved.includes(provider.id))
        .sort((a, b) => a.label.localeCompare(b.label))
        .map(provider => new Option(provider.label, provider.id));

    providerOptions(selector).remove();
    $(selector).append(savedOptions, otherOptions).trigger('change.select2');
    updateModelProvidersWarning(selector);
}

/**
 * @param {string} selector
 * @param {string} model
 */
export async function syncModelProviders(selector, model) {
    const config = MODEL_PROVIDER_SELECTS[selector];
    if (!config) {
        return;
    }

    /** @type {{ providers: ModelProvider[] | null }} */
    const lookup = { providers: null };
    modelProviderLookups.set(selector, lookup);
    renderModelProviders(selector, getSelectedModelProviders(selector));

    try {
        const { selectable, providers } = await config.getChoice(model);
        if (modelProviderLookups.get(selector) !== lookup) {
            return;
        }
        lookup.providers = providers;
        if (!selectable) {
            providerOptions(selector).prop('selected', false);
            $(selector).trigger('change');
        }
        renderModelProviders(selector, getSelectedModelProviders(selector));
    } catch (error) {
        console.error(`Failed to list the providers of ${model}`, error);
    }
}

/**
 * @param {string} selector
 */
export function updateModelProvidersWarning(selector) {
    const config = MODEL_PROVIDER_SELECTS[selector];
    if (!config) {
        return;
    }
    const { warning, fallbacks } = config;
    const providers = modelProviderLookups.get(selector)?.providers;
    const selected = getSelectedModelProviders(selector);
    const unserved = Array.isArray(providers)
        && selected.length > 0
        && selected.every(id => providers.every(provider => provider.id !== id));
    const fallsBack = fallbacks !== undefined && $(fallbacks).prop('checked');
    $(warning).toggleClass('displayNone', !unserved || fallsBack);
}

export function initModelProviders() {
    onDrawerHydrated('rm_api_block', () => {
        if (isMobile()) {
            return;
        }

        const providersSelect = $('.openrouter_providers');
        const nanoGptProvidersSelect = $('#nanogpt_provider');

        $('.openrouter_quantizations').select2({
            closeOnSelect: false,
            placeholder: t`Select quantizations. No selection = all quantizations.`,
            searchInputCssClass: 'text_pole',
            searchInputPlaceholder: t`Search quantizations...`,
            width: '100%',
        });
        providersSelect.select2({
            sorter: data => data.sort((a, b) => a.text.localeCompare(b.text)),
            placeholder: t`Select providers. No selection = all providers.`,
            searchInputPlaceholder: t`Search providers...`,
            searchInputCssClass: 'text_pole',
            width: '100%',
            closeOnSelect: false,
        });
        providersSelect.on('select2:select', function (/** @type {any} */ evt) {
            const element = evt.params.data.element;
            const $element = $(element);

            $element.detach();
            $(this).append($element);
            $(this).trigger('change');
        });
        nanoGptProvidersSelect.select2({
            sorter: data => data.sort((a, b) => a.text.localeCompare(b.text)),
            placeholder: t`Select providers. No selection = all providers.`,
            searchInputPlaceholder: t`Search providers...`,
            searchInputCssClass: 'text_pole',
            width: '100%',
            allowClear: true,
        });
    });
}
