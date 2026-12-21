// @ts-check

/**
 * Frontend mirror of Rust `settings_fields.rs`'s 5-section user settings partition.
 * Excludes Persona tables (`power_user.personas`, `power_user.persona_descriptions`)
 * and decoupled global variables (`extension_settings.variables.global`).
 */

/** @typedef {'appearance' | 'presets' | 'layout' | 'persona_state' | 'core'} SettingsSectionKey */

/** @type {readonly SettingsSectionKey[]} */
export const SETTINGS_SECTION_KEYS = Object.freeze([
    'appearance', 'presets', 'layout', 'persona_state', 'core',
]);

/**
 * @param {Array<[SettingsSectionKey, readonly string[]]>} groups
 * @returns {Readonly<Record<string, SettingsSectionKey>>}
 */
function buildFieldMap(groups) {
    /** @type {Record<string, SettingsSectionKey>} */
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

/** @param {unknown} value @returns {value is Record<string, any>} */
function isPlainObject(value) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value));
}

/**
 * Partition a full ST settings payload into the 5 disjoint storage sections without mutating input.
 * Excludes `power_user.personas`, `power_user.persona_descriptions`, and `extension_settings.variables.global`.
 * @param {any} payload
 * @returns {Record<SettingsSectionKey, Record<string, any>>}
 */
export function partitionSettingsIntoSections(payload) {
    /** @type {Record<SettingsSectionKey, Record<string, any>>} */
    const sections = { appearance: {}, presets: {}, layout: {}, persona_state: {}, core: {} };
    if (!isPlainObject(payload)) return sections;

    for (const [key, value] of Object.entries(payload)) {
        if (value === undefined) continue;

        if (key === 'power_user' && isPlainObject(value)) {
            /** @type {Record<string, any>} */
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
            /** @type {Record<string, any>} */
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
            /** @type {Record<string, any>} */
            const coreExt = {};
            for (const [extKey, extVal] of Object.entries(value)) {
                if (extVal === undefined) continue;
                if (extKey === 'connectionManager' && isPlainObject(extVal)) {
                    /** @type {Record<string, any>} */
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
                    /** @type {Record<string, any>} */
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

/**
 * Serialize each partitioned section deterministically for dirty-checking.
 * @param {Record<SettingsSectionKey, Record<string, any>>} sections
 * @returns {Record<SettingsSectionKey, string>}
 */
export function serializeSettingsSections(sections) {
    /** @type {Record<string, string>} */
    const serialized = {};
    for (const key of SETTINGS_SECTION_KEYS) {
        const text = JSON.stringify(sections[key] ?? {});
        if (typeof text !== 'string') throw new Error(`Settings section '${key}' is not JSON serializable`);
        serialized[key] = text;
    }
    return /** @type {Record<SettingsSectionKey, string>} */ (serialized);
}

/** @param {string | Iterable<string> | null | undefined} sectionHint @returns {SettingsSectionKey[] | null} */
function normalizeSectionHint(sectionHint) {
    if (!sectionHint) return null;
    const rawList = typeof sectionHint === 'string' ? [sectionHint] : Array.from(sectionHint);
    /** @type {SettingsSectionKey[]} */
    const valid = [];
    for (const item of rawList) {
        const key = /** @type {SettingsSectionKey} */ (item);
        if (SETTINGS_SECTION_KEYS.includes(key) && !valid.includes(key)) valid.push(key);
    }
    return valid.length > 0 ? valid : null;
}

/**
 * Compare partitioned sections against the last serialized baseline, returning detached
 * JSON snapshots for ONLY the dirty sections and the updated serialized map.
 * @param {Record<SettingsSectionKey, Record<string, any>>} nextSections
 * @param {Partial<Record<SettingsSectionKey, string>> | null | undefined} baselineSerialized
 * @param {string | Iterable<string> | null} [sectionHint]
 * @returns {{ dirtySections: Record<string, Record<string, any>>; nextSerialized: Record<string, string> }}
 */
export function diffDirtySections(nextSections, baselineSerialized, sectionHint = null) {
    const hinted = normalizeSectionHint(sectionHint);
    const hasCompleteBaseline = Boolean(
        baselineSerialized && SETTINGS_SECTION_KEYS.every(key => typeof baselineSerialized[key] === 'string'),
    );
    const keysToInspect = hinted && hasCompleteBaseline ? hinted : SETTINGS_SECTION_KEYS;
    /** @type {Record<string, Record<string, any>>} */
    const dirtySections = {};
    /** @type {Record<string, string>} */
    const nextSerialized = hasCompleteBaseline ? { ...baselineSerialized } : {};

    for (const key of keysToInspect) {
        const serialized = JSON.stringify(nextSections[key] ?? {});
        if (typeof serialized !== 'string') throw new Error(`Settings section '${key}' is not JSON serializable`);
        nextSerialized[key] = serialized;
        if (!baselineSerialized || baselineSerialized[key] !== serialized) {
            dirtySections[key] = JSON.parse(serialized);
        }
    }
    return { dirtySections, nextSerialized };
}
