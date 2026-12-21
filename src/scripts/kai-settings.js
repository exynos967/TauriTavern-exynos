import { initSortableList, setSortableListEnabled } from './sortable-list.js';
import { restoreNumericInput, showNumericAdjustments } from './dom-handlers.js';
import {
    saveSettingsDebounced,
    getStoppingStrings,
    substituteParams,
    setGenerationParamsFromPreset,
    eventSource,
    event_types,
} from '../script.js';
import { t } from './i18n.js';
import { capturePresetRevisions } from './util/preset-revision-store.js';
import { onDocumentInput } from './tauri/document-input-dispatch.js';
import { isDrawerHydrated, onDrawerHydrated } from '../tauri/main/services/drawer-runtime/drawer-hydrator.js';

export let koboldai_settings;
export let koboldai_setting_names;

export const kai_settings = {
    temp: 1,
    rep_pen: 1,
    rep_pen_range: 0,
    top_p: 1,
    min_p: 0,
    top_a: 1,
    top_k: 0,
    typical: 1,
    tfs: 1,
    rep_pen_slope: 0.9,
    sampler_order: [0, 1, 2, 3, 4, 5, 6],
    mirostat: 0,
    mirostat_tau: 5.0,
    mirostat_eta: 0.1,
    use_default_badwordsids: false,
    grammar: '',
    seed: -1,
    api_server: '',
    preset_settings: 'gui',
    extensions: {},
};

const defaultValues = Object.freeze(structuredClone(kai_settings));
const KOBOLDCPP_ORDER = [6, 0, 1, 3, 4, 2, 5];

function selectKoboldGuiPreset() {
    $('#settings_preset option[value=gui]')
        .attr('selected', 'true')
        .trigger('change');
}

let koboldSettingsLoaded = false;

function syncKoboldLeftNavDom() {
    if (!koboldSettingsLoaded || !isDrawerHydrated('left-nav-panel')) {
        return;
    }

    $('#settings_preset').empty();
    $('#settings_preset').append('<option value="gui">GUI KoboldAI Settings</option>');
    for (const [item, i] of Object.entries(koboldai_setting_names)) {
        $('#settings_preset').append(`<option value=${i}>${item}</option>`);
    }

    if (kai_settings.preset_settings == 'gui') {
        selectKoboldGuiPreset();
    } else if (typeof koboldai_setting_names[kai_settings.preset_settings] !== 'undefined') {
        $(`#settings_preset option[value=${koboldai_setting_names[kai_settings.preset_settings]}]`)
            .attr('selected', 'true');
    } else {
        kai_settings.preset_settings = 'gui';
        selectKoboldGuiPreset();
    }

    loadKoboldSettingsFromPreset(kai_settings, []);
}

export function loadKoboldSettings(data, preset, settings, adjustments = []) {
    capturePresetRevisions(data?.preset_revisions);
    koboldai_setting_names = data.koboldai_setting_names;
    koboldai_settings = data.koboldai_settings;
    koboldai_settings.forEach(function (item, i) {
        koboldai_settings[i] = JSON.parse(item);
    });

    const names = {};
    koboldai_setting_names.forEach(function (item, i) {
        names[item] = i;
    });
    koboldai_setting_names = names;

    kai_settings.preset_settings = preset.preset_settings ?? settings.preset_settings;
    kai_settings.api_server = preset.api_server ?? settings.api_server;

    if (kai_settings.preset_settings != 'gui' && typeof koboldai_setting_names[kai_settings.preset_settings] === 'undefined') {
        kai_settings.preset_settings = 'gui';
    }

    koboldSettingsLoaded = true;
    loadKoboldSettingsFromPreset(preset, adjustments);
    syncKoboldLeftNavDom();
}

function loadKoboldSettingsFromPreset(preset, adjustments) {
    for (const name of Object.keys(kai_settings)) {
        if (name === 'extensions') {
            kai_settings.extensions = preset.extensions || {};
            continue;
        }

        const value = preset[name] ?? defaultValues[name];
        const slider = sliders.find(x => x.name === name);

        if (!slider) {
            continue;
        }

        const control = $(slider.sliderId);
        if (control.is('input[type=range], input[type=number]')) restoreNumericInput(control[0], value, adjustments, t`KoboldAI`);
        else if (control.length) control.val(value).trigger('input');
        else slider.setValue(value); // Sampler order has no scalar input.
    }

    if (Object.hasOwn(preset, 'use_default_badwordsids')) {
        kai_settings.use_default_badwordsids = preset.use_default_badwordsids;
        $('#use_default_badwordsids').prop('checked', kai_settings.use_default_badwordsids);
    }
}

/**
 * Gets the Kobold generation data (consumed by AI Horde).
 * @param {string} finalPrompt Final text prompt.
 * @param {object} settings Settings preset object.
 * @param {number} maxLength Maximum length.
 * @param {number} maxContextLength Maximum context length.
 * @param {boolean} isHorde True if the generation is for a horde, false otherwise.
 * @param {string} type Generation type.
 * @returns {object} Kobold generation data.
 */
export function getKoboldGenerationData(finalPrompt, settings, maxLength, maxContextLength, isHorde, type) {
    const isImpersonate = type === 'impersonate';
    const isContinue = type === 'continue';
    const sampler_order = kai_settings.sampler_order || settings.sampler_order;

    return {
        prompt: finalPrompt,
        type,
        gui_settings: false,
        sampler_order: sampler_order,
        max_context_length: Number(maxContextLength),
        max_length: maxLength,
        rep_pen: Number(kai_settings.rep_pen),
        rep_pen_range: Number(kai_settings.rep_pen_range),
        rep_pen_slope: kai_settings.rep_pen_slope,
        temperature: Number(kai_settings.temp),
        tfs: kai_settings.tfs,
        top_a: kai_settings.top_a,
        top_k: kai_settings.top_k,
        top_p: kai_settings.top_p,
        min_p: isHorde ? kai_settings.min_p : undefined,
        typical: kai_settings.typical,
        use_world_info: false,
        singleline: false,
        stop_sequence: isHorde ? getStoppingStrings(isImpersonate, isContinue) : undefined,
        streaming: false,
        can_abort: false,
        mirostat: isHorde ? kai_settings.mirostat : undefined,
        mirostat_tau: isHorde ? kai_settings.mirostat_tau : undefined,
        mirostat_eta: isHorde ? kai_settings.mirostat_eta : undefined,
        use_default_badwordsids: isHorde ? kai_settings.use_default_badwordsids : undefined,
        grammar: isHorde ? substituteParams(kai_settings.grammar) : undefined,
        grammar_retain_state: undefined,
        sampler_seed: kai_settings.seed >= 0 ? kai_settings.seed : undefined,
        api_server: kai_settings.api_server,
    };
}

const sliders = [
    { name: 'temp', sliderId: '#temp', counterId: '#temp_counter', format: (val) => Number(val).toFixed(2), setValue: (val) => { kai_settings.temp = Number(val); } },
    { name: 'rep_pen', sliderId: '#rep_pen', counterId: '#rep_pen_counter', format: (val) => Number(val).toFixed(2), setValue: (val) => { kai_settings.rep_pen = Number(val); } },
    { name: 'rep_pen_range', sliderId: '#rep_pen_range', counterId: '#rep_pen_range_counter', format: (val) => val, setValue: (val) => { kai_settings.rep_pen_range = Number(val); } },
    { name: 'top_p', sliderId: '#top_p', counterId: '#top_p_counter', format: (val) => val, setValue: (val) => { kai_settings.top_p = Number(val); } },
    { name: 'min_p', sliderId: '#min_p', counterId: '#min_p_counter', format: (val) => val, setValue: (val) => { kai_settings.min_p = Number(val); } },
    { name: 'top_a', sliderId: '#top_a', counterId: '#top_a_counter', format: (val) => val, setValue: (val) => { kai_settings.top_a = Number(val); } },
    { name: 'top_k', sliderId: '#top_k', counterId: '#top_k_counter', format: (val) => val, setValue: (val) => { kai_settings.top_k = Number(val); } },
    { name: 'typical', sliderId: '#typical_p', counterId: '#typical_p_counter', format: (val) => val, setValue: (val) => { kai_settings.typical = Number(val); } },
    { name: 'tfs', sliderId: '#tfs', counterId: '#tfs_counter', format: (val) => val, setValue: (val) => { kai_settings.tfs = Number(val); } },
    { name: 'rep_pen_slope', sliderId: '#rep_pen_slope', counterId: '#rep_pen_slope_counter', format: (val) => val, setValue: (val) => { kai_settings.rep_pen_slope = Number(val); } },
    { name: 'sampler_order', sliderId: '#no_op_selector', counterId: '#no_op_selector', format: (val) => val, setValue: (val) => { sortItemsByOrder(val); kai_settings.sampler_order = val; } },
    { name: 'mirostat', sliderId: '#mirostat_mode_kobold', counterId: '#mirostat_mode_counter_kobold', format: (val) => val, setValue: (val) => { kai_settings.mirostat = Number(val); } },
    { name: 'mirostat_tau', sliderId: '#mirostat_tau_kobold', counterId: '#mirostat_tau_counter_kobold', format: (val) => val, setValue: (val) => { kai_settings.mirostat_tau = Number(val); } },
    { name: 'mirostat_eta', sliderId: '#mirostat_eta_kobold', counterId: '#mirostat_eta_counter_kobold', format: (val) => val, setValue: (val) => { kai_settings.mirostat_eta = Number(val); } },
    { name: 'grammar', sliderId: '#grammar', counterId: '#grammar_counter_kobold', format: (val) => val, setValue: (val) => { kai_settings.grammar = val; } },
    { name: 'seed', sliderId: '#seed_kobold', counterId: '#seed_counter_kobold', format: (val) => val, setValue: (val) => { kai_settings.seed = Number(val); } },
];

/**
 * Sorts the sampler items by the given order.
 * @param {any[]} orderArray Sampler order array.
 */
function sortItemsByOrder(orderArray) {
    console.debug('Preset samplers order: ' + orderArray);
    const $draggableItems = $('#kobold_order');

    for (let i = 0; i < orderArray.length; i++) {
        const index = orderArray[i];
        const $item = $draggableItems.find(`[data-id="${index}"]`).detach();
        $draggableItems.append($item);
    }
}

export function initKoboldSettings() {
    sliders.forEach(slider => {
        onDocumentInput(slider.sliderId, function () {
            const value = $(this).val();
            const formattedValue = slider.format(value);
            slider.setValue(value);
            $(slider.counterId).val(formattedValue);
            saveSettingsDebounced();
        });
    });

    onDrawerHydrated('left-nav-panel', () => {
        $('#use_default_badwordsids').on('input', function () {
            const value = !!$(this).prop('checked');
            kai_settings.use_default_badwordsids = value;
            saveSettingsDebounced();
        });

        initSortableList(document.getElementById('kobold_order'), saveSamplingOrder);

        $('#samplers_order_recommended').on('click', function () {
            kai_settings.sampler_order = KOBOLDCPP_ORDER;
            sortItemsByOrder(kai_settings.sampler_order);
            saveSettingsDebounced();
        });

        $('#settings_preset').on('change', async function () {
            const selected = $(this).find(':selected');
            if (selected.val() != 'gui') {
                kai_settings.preset_settings = selected.text();
                const preset = koboldai_settings[koboldai_setting_names[kai_settings.preset_settings]];
                const adjustments = [];
                setGenerationParamsFromPreset(preset, adjustments);
                loadKoboldSettingsFromPreset(preset, adjustments);
                showNumericAdjustments(adjustments);
                $('#kobold_api-settings').find('input').prop('disabled', false);
                $('#kobold_api-settings').css('opacity', 1.0);
                setSortableListEnabled(document.getElementById('kobold_order'), true);
            } else {
                kai_settings.preset_settings = 'gui';

                $('#kobold_api-settings').find('input').prop('disabled', true);
                $('#kobold_api-settings').css('opacity', 0.5);

                setSortableListEnabled(document.getElementById('kobold_order'), false);
            }
            saveSettingsDebounced();
            await eventSource.emit(event_types.PRESET_CHANGED, { apiId: 'kobold', name: kai_settings.preset_settings });
        });

        syncKoboldLeftNavDom();
    });
}

function saveSamplingOrder() {
    kai_settings.sampler_order = $('#kobold_order').children().map((_, item) => $(item).data('id')).get();
    saveSettingsDebounced();
}
