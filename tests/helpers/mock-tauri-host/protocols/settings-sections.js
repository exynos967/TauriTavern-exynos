/**
 * Self-contained mirror of the 5-section user settings partition for mock-tauri-host
 * (avoids unmapped /scripts/... imports under stripped production dist-frontend bundles).
 */

export const SETTINGS_SECTION_KEYS = Object.freeze([
    'appearance', 'presets', 'layout', 'persona_state', 'core',
]);

function buildFieldMap(groups) {
    const map = Object.create(null);
    for (const [section, fields] of groups) {
        for (const field of fields) map[field] = section;
    }
    return Object.freeze(map);
}

const ROOT_FIELD_TO_SECTION = buildFieldMap([
    ['appearance', ['background']],
    ['presets', [
        'main_api', 'selected_proxy', 'amount_gen', 'max_context',
        'oai_settings', 'nai_settings', 'kai_settings', 'textgenerationwebui_settings',
        'horde_settings', 'preset_settings', 'preset_settings_novel',
    ]],
    ['persona_state', ['username', 'user_avatar']],
    ['layout', ['firstRun', 'currentVersion', 'active_character', 'active_group', 'selected_button']],
]);

const POWER_USER_FIELD_TO_SECTION = buildFieldMap([
    ['appearance', [
        'theme', 'theme_fallback', 'theme_bindings', 'blur_strength',
        'main_text_color', 'italics_text_color', 'underline_text_color', 'quote_text_color',
        'blur_tint_color', 'chat_tint_color', 'user_mes_blur_tint_color', 'bot_mes_blur_tint_color',
        'shadow_color', 'shadow_width', 'border_color', 'font_scale',
        'fast_ui_mode', 'waifuMode', 'avatar_style', 'chat_display',
        'toastr_position', 'noShadows', 'chat_width', 'timer_enabled',
        'timestamps_enabled', 'timestamp_model_icon', 'mesIDDisplay_enabled', 'hideChatAvatars_enabled',
        'message_token_count_enabled', 'message_ttft_enabled', 'message_token_rate_enabled', 'message_cache_enabled',
        'expand_message_actions', 'enableZenSliders', 'enableLabMode', 'hotswap_enabled',
        'custom_css', 'bogus_folders', 'zoomed_avatar_magnification', 'reduced_motion',
        'compact_input_area', 'show_swipe_num_all_messages', 'click_to_edit', 'media_display',
    ]],
    ['presets', ['instruct', 'context', 'sysprompt', 'reasoning']],
    ['persona_state', [
        'default_persona', 'persona_description', 'persona_description_position',
        'persona_description_depth', 'persona_description_role', 'persona_description_lorebook',
        'persona_show_notifications', 'persona_auto_lock', 'persona_allow_multi_connections',
    ]],
    ['layout', [
        'movingUI', 'movingUIState', 'movingUIPreset', 'mobile_immersive_fullscreen',
        'charListGrid', 'sort_field', 'sort_order', 'sort_rule', 'persona_sort_order',
        'show_tag_filters', 'show_tag_filters_group_candidates', 'show_tag_filters_group_members', 'aux_field',
    ]],
]);

const EXCLUDED_POWER_USER_FIELDS = new Set(['personas', 'persona_descriptions']);
const PRESET_CONNECTION_MANAGER_FIELDS = new Set(['selectedProfile', 'selectedItem']);
const LAYOUT_ACCOUNT_STORAGE_FIELDS = new Set([
    'Characters_PerPage', 'Personas_PerPage', 'Personas_GridView',
    'GroupMembers_PerPage', 'GroupCandidates_PerPage', 'FeatherlessModels_PerPage',
    'WI_PerPage', 'WINavLockOn', 'WINavOpened', 'LNavLockOn', 'LNavOpened',
    'NavLockOn', 'NavOpened', 'SelectedNavTab', 'characterSearchFormVisible',
    'world_info_sort_order', 'DataBank_sortField', 'DataBank_sortOrder',
]);

function isPlainObject(value) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value));
}

export function partitionSettingsIntoSections(payload) {
    const sections = { appearance: {}, presets: {}, layout: {}, persona_state: {}, core: {} };
    if (!isPlainObject(payload)) return sections;

    for (const [key, value] of Object.entries(payload)) {
        if (value === undefined) continue;

        if (key === 'power_user' && isPlainObject(value)) {
            const corePowerUser = {};
            for (const [puKey, puVal] of Object.entries(value)) {
                if (puVal === undefined || EXCLUDED_POWER_USER_FIELDS.has(puKey)) continue;
                const target = POWER_USER_FIELD_TO_SECTION[puKey];
                if (target) {
                    sections[target].power_user ??= {};
                    sections[target].power_user[puKey] = puVal;
                } else {
                    corePowerUser[puKey] = puVal;
                }
            }
            sections.core.power_user = corePowerUser;
            continue;
        }

        if (key === 'accountStorage' && isPlainObject(value)) {
            const coreAccountStorage = {};
            for (const [accKey, accVal] of Object.entries(value)) {
                if (accVal === undefined) continue;
                if (LAYOUT_ACCOUNT_STORAGE_FIELDS.has(accKey)) {
                    sections.layout.accountStorage ??= {};
                    sections.layout.accountStorage[accKey] = accVal;
                } else {
                    coreAccountStorage[accKey] = accVal;
                }
            }
            sections.core.accountStorage = coreAccountStorage;
            continue;
        }

        if (key === 'extension_settings' && isPlainObject(value)) {
            const coreExt = {};
            for (const [extKey, extVal] of Object.entries(value)) {
                if (extVal === undefined) continue;
                if (extKey === 'connectionManager' && isPlainObject(extVal)) {
                    const coreConn = {};
                    for (const [cmKey, cmVal] of Object.entries(extVal)) {
                        if (cmVal === undefined) continue;
                        if (PRESET_CONNECTION_MANAGER_FIELDS.has(cmKey)) {
                            sections.presets.extension_settings ??= {};
                            sections.presets.extension_settings.connectionManager ??= {};
                            sections.presets.extension_settings.connectionManager[cmKey] = cmVal;
                        } else {
                            coreConn[cmKey] = cmVal;
                        }
                    }
                    coreExt.connectionManager = coreConn;
                    continue;
                }
                if (extKey === 'variables' && isPlainObject(extVal)) {
                    const coreVars = {};
                    for (const [varKey, varVal] of Object.entries(extVal)) {
                        if (varVal === undefined || varKey === 'global') continue;
                        coreVars[varKey] = varVal;
                    }
                    coreExt.variables = coreVars;
                    continue;
                }
                coreExt[extKey] = extVal;
            }
            sections.core.extension_settings = coreExt;
            continue;
        }

        const rootSection = ROOT_FIELD_TO_SECTION[key] ?? 'core';
        sections[rootSection][key] = value;
    }

    return sections;
}

function mergeSectionObject(target, source) {
    if (!isPlainObject(source)) return;
    for (const [key, value] of Object.entries(source)) {
        if (key === 'power_user' && isPlainObject(value)) {
            target.power_user = { ...(isPlainObject(target.power_user) ? target.power_user : {}), ...value };
        } else if (key === 'accountStorage' && isPlainObject(value)) {
            target.accountStorage = { ...(isPlainObject(target.accountStorage) ? target.accountStorage : {}), ...value };
        } else if (key === 'extension_settings' && isPlainObject(value)) {
            const existingExt = isPlainObject(target.extension_settings) ? { ...target.extension_settings } : {};
            for (const [extKey, extVal] of Object.entries(value)) {
                if (extKey === 'connectionManager' && isPlainObject(extVal)) {
                    existingExt.connectionManager = {
                        ...(isPlainObject(existingExt.connectionManager) ? existingExt.connectionManager : {}),
                        ...extVal,
                    };
                } else if (extKey === 'variables' && isPlainObject(extVal)) {
                    existingExt.variables = {
                        ...(isPlainObject(existingExt.variables) ? existingExt.variables : {}),
                        ...extVal,
                    };
                } else {
                    existingExt[extKey] = extVal;
                }
            }
            target.extension_settings = existingExt;
        } else {
            target[key] = value;
        }
    }
}

export function mergeSettingsSections(currentSettings, submittedSections) {
    const sections = partitionSettingsIntoSections(currentSettings);
    for (const [sectionKey, sectionValue] of Object.entries(submittedSections ?? {})) {
        sections[sectionKey] = isPlainObject(sectionValue) ? structuredClone(sectionValue) : {};
    }

    const merged = {};
    for (const key of SETTINGS_SECTION_KEYS) {
        mergeSectionObject(merged, sections[key]);
    }

    // Preserve decoupled global variables from the stored settings document.
    const existingGlobals = currentSettings?.extension_settings?.variables?.global;
    if (existingGlobals !== undefined) {
        merged.extension_settings ??= {};
        merged.extension_settings.variables ??= {};
        merged.extension_settings.variables.global = structuredClone(existingGlobals);
    }

    return merged;
}

function canonicalizeValue(value) {
    if (Array.isArray(value)) {
        return value.map(canonicalizeValue);
    }
    if (isPlainObject(value)) {
        const sorted = {};
        for (const key of Object.keys(value).sort()) {
            const entry = value[key];
            if (entry !== undefined) {
                sorted[key] = canonicalizeValue(entry);
            }
        }
        return sorted;
    }
    return value;
}

export function canonicalSectionJson(section) {
    return JSON.stringify(canonicalizeValue(section ?? {}));
}
