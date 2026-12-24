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

const MURMUR_C1 = 0x239b961b | 0;
const MURMUR_C2 = 0xab0e9789 | 0;
const MURMUR_C3 = 0x38b34ae5 | 0;
const MURMUR_C4 = 0xa1e38b93 | 0;

const TAG_NULL = 1;
const TAG_FALSE = 2;
const TAG_TRUE = 3;
const TAG_NUMBER = 4;
const TAG_STRING = 5;
const TAG_ARRAY_START = 6;
const TAG_ARRAY_END = 7;
const TAG_OBJECT_START = 8;
const TAG_OBJECT_END = 9;
const TAG_KEY = 10;

const FLOAT64_VIEW = new DataView(new ArrayBuffer(8));

/** @param {number} x @param {number} r @returns {number} */
function rotl32(x, r) {
    return (x << r) | (x >>> (32 - r));
}

/** @param {number} h @returns {number} */
function fmix32(h) {
    h ^= h >>> 16;
    h = Math.imul(h, 0x85ebca6b);
    h ^= h >>> 13;
    h = Math.imul(h, 0xc2b2ae35);
    h ^= h >>> 16;
    return h | 0;
}

/** @param {number} n @returns {string} */
function hex32(n) {
    return (n >>> 0).toString(16).padStart(8, '0');
}

/**
 * Zero-allocation streaming 128-bit MurmurHash3-x86-128 accumulator over 32-bit words.
 * Uses a single Int32Array(7) to keep 32-bit state unboxed in V8 instead of overflowing 31-bit Smi properties.
 */
class CanonicalJsonHasher {
    constructor() {
        // [h1, h2, h3, h4, w0, w1, w2]
        const s = new Int32Array(7);
        s[0] = 0x6a09e667 | 0;
        s[1] = 0xbb67ae85 | 0;
        s[2] = 0x3c6ef372 | 0;
        s[3] = 0xa54ff53a | 0;
        this.state = s;
        this.pos = 0;
        this.totalWords = 0;
    }

    /** @param {number} word */
    pushWord(word) {
        const s = this.state;
        const w = word | 0;
        this.totalWords += 1;
        const pos = this.pos;
        if (pos < 3) {
            s[4 + pos] = w;
            this.pos = pos + 1;
        } else {
            this.mixBlock(
                /** @type {number} */ (s[4]),
                /** @type {number} */ (s[5]),
                /** @type {number} */ (s[6]),
                w,
            );
            this.pos = 0;
        }
    }

    /** @param {string} str */
    pushString(str) {
        const len = str.length;
        this.pushWord(len);
        let i = 0;
        // Fill any partial buffered block first so the bulk loop can mix 4 words directly.
        while (this.pos !== 0 && i + 1 < len) {
            this.pushWord(str.charCodeAt(i) | (str.charCodeAt(i + 1) << 16));
            i += 2;
        }
        if (this.pos === 0) {
            while (i + 7 < len) {
                const k1 = str.charCodeAt(i) | (str.charCodeAt(i + 1) << 16);
                const k2 = str.charCodeAt(i + 2) | (str.charCodeAt(i + 3) << 16);
                const k3 = str.charCodeAt(i + 4) | (str.charCodeAt(i + 5) << 16);
                const k4 = str.charCodeAt(i + 6) | (str.charCodeAt(i + 7) << 16);
                this.mixBlock(k1, k2, k3, k4);
                this.totalWords += 4;
                i += 8;
            }
        }
        for (; i + 1 < len; i += 2) {
            this.pushWord(str.charCodeAt(i) | (str.charCodeAt(i + 1) << 16));
        }
        if (i < len) {
            this.pushWord(str.charCodeAt(i));
        }
    }

    /** @param {number} k1 @param {number} k2 @param {number} k3 @param {number} k4 */
    mixBlock(k1, k2, k3, k4) {
        const s = this.state;
        let h1 = /** @type {number} */ (s[0]);
        let h2 = /** @type {number} */ (s[1]);
        let h3 = /** @type {number} */ (s[2]);
        let h4 = /** @type {number} */ (s[3]);

        k1 = Math.imul(k1, MURMUR_C1);
        k1 = rotl32(k1, 15);
        k1 = Math.imul(k1, MURMUR_C2);
        h1 ^= k1;
        h1 = rotl32(h1, 19);
        h1 = (h1 + h2) | 0;
        h1 = (Math.imul(h1, 5) + 0x561ccd1b) | 0;

        k2 = Math.imul(k2, MURMUR_C2);
        k2 = rotl32(k2, 16);
        k2 = Math.imul(k2, MURMUR_C3);
        h2 ^= k2;
        h2 = rotl32(h2, 17);
        h2 = (h2 + h3) | 0;
        h2 = (Math.imul(h2, 5) + 0x0bcaa747) | 0;

        k3 = Math.imul(k3, MURMUR_C3);
        k3 = rotl32(k3, 17);
        k3 = Math.imul(k3, MURMUR_C4);
        h3 ^= k3;
        h3 = rotl32(h3, 15);
        h3 = (h3 + h4) | 0;
        h3 = (Math.imul(h3, 5) + 0x96cd1c35) | 0;

        k4 = Math.imul(k4, MURMUR_C4);
        k4 = rotl32(k4, 18);
        k4 = Math.imul(k4, MURMUR_C1);
        h4 ^= k4;
        h4 = rotl32(h4, 13);
        h4 = (h4 + h1) | 0;
        h4 = (Math.imul(h4, 5) + 0x32ac3b17) | 0;

        s[0] = h1;
        s[1] = h2;
        s[2] = h3;
        s[3] = h4;
    }

    /** @returns {string} */
    finish() {
        const s = this.state;
        let h1 = /** @type {number} */ (s[0]);
        let h2 = /** @type {number} */ (s[1]);
        let h3 = /** @type {number} */ (s[2]);
        let h4 = /** @type {number} */ (s[3]);

        if (this.pos >= 3) {
            let k3 = Math.imul(/** @type {number} */ (s[6]), MURMUR_C3);
            k3 = rotl32(k3, 17);
            k3 = Math.imul(k3, MURMUR_C4);
            h3 ^= k3;
        }
        if (this.pos >= 2) {
            let k2 = Math.imul(/** @type {number} */ (s[5]), MURMUR_C2);
            k2 = rotl32(k2, 16);
            k2 = Math.imul(k2, MURMUR_C3);
            h2 ^= k2;
        }
        if (this.pos >= 1) {
            let k1 = Math.imul(/** @type {number} */ (s[4]), MURMUR_C1);
            k1 = rotl32(k1, 15);
            k1 = Math.imul(k1, MURMUR_C2);
            h1 ^= k1;
        }

        const lenLo = this.totalWords | 0;
        const lenHi = Math.floor(this.totalWords / 0x100000000) | 0;
        h1 ^= lenLo;
        h2 ^= lenLo ^ lenHi;
        h3 ^= lenLo;
        h4 ^= lenLo ^ lenHi;

        h1 = (h1 + h2) | 0;
        h1 = (h1 + h3) | 0;
        h1 = (h1 + h4) | 0;
        h2 = (h2 + h1) | 0;
        h3 = (h3 + h1) | 0;
        h4 = (h4 + h1) | 0;

        h1 = fmix32(h1);
        h2 = fmix32(h2);
        h3 = fmix32(h3);
        h4 = fmix32(h4);

        h1 = (h1 + h2) | 0;
        h1 = (h1 + h3) | 0;
        h1 = (h1 + h4) | 0;
        h2 = (h2 + h1) | 0;
        h3 = (h3 + h1) | 0;
        h4 = (h4 + h1) | 0;

        return hex32(h1) + hex32(h2) + hex32(h3) + hex32(h4);
    }
}

/** @param {unknown} value @returns {boolean} */
function isOmittedJsonValue(value) {
    const type = typeof value;
    return type === 'undefined' || type === 'function' || type === 'symbol';
}

const OBJECT_TO_STRING = Object.prototype.toString;

/**
 * Apply JSON.stringify's `.toJSON(key)` hook and boxed-primitive unwrapping once.
 * Uses internal-slot brand checks matching ECMA-262 `SerializeJSONProperty`, so
 * cross-realm boxed primitives unwrap while `Object.create(Number.prototype)` and
 * Proxy wrappers serialize as objects without throwing.
 * @param {any} value
 * @param {string | number} key
 * @returns {any}
 */
function resolveJsonValue(value, key) {
    if (value != null && (typeof value === 'object' || typeof value === 'bigint')) {
        const toJson = value.toJSON;
        if (typeof toJson === 'function') {
            value = toJson.call(value, typeof key === 'string' ? key : String(key));
        }
    }
    if (value !== null && typeof value === 'object') {
        const tag = OBJECT_TO_STRING.call(value);
        if (tag === '[object Number]') {
            try {
                Number.prototype.valueOf.call(value);
                return Number(value);
            } catch {
                // Not a real boxed Number (e.g. Object.create(Number.prototype) or Proxy).
            }
        } else if (tag === '[object String]') {
            try {
                String.prototype.valueOf.call(value);
                return String(value);
            } catch {
                // Not a real boxed String.
            }
        } else if (tag === '[object Boolean]') {
            try {
                return Boolean.prototype.valueOf.call(value);
            } catch {
                // Not a real boxed Boolean.
            }
        } else if (tag === '[object BigInt]') {
            try {
                return BigInt.prototype.valueOf.call(value);
            } catch {
                // Not a real boxed BigInt.
            }
        }
    }
    return value;
}

/**
 * Stream a resolved JSON value into `hasher` using prefix-free type tags and length prefixes.
 * @param {CanonicalJsonHasher} hasher
 * @param {any} value
 * @param {Set<object>} ancestors
 */
function writeCanonicalJsonValue(hasher, value, ancestors) {
    if (value === null) {
        hasher.pushWord(TAG_NULL);
        return;
    }
    const type = typeof value;
    if (type === 'boolean') {
        hasher.pushWord(value ? TAG_TRUE : TAG_FALSE);
        return;
    }
    if (type === 'number') {
        if (!Number.isFinite(value)) {
            hasher.pushWord(TAG_NULL);
            return;
        }
        FLOAT64_VIEW.setFloat64(0, value === 0 ? 0 : value, true);
        hasher.pushWord(TAG_NUMBER);
        hasher.pushWord(FLOAT64_VIEW.getUint32(0, true));
        hasher.pushWord(FLOAT64_VIEW.getUint32(4, true));
        return;
    }
    if (type === 'string') {
        hasher.pushWord(TAG_STRING);
        hasher.pushString(value);
        return;
    }
    if (type === 'bigint') {
        throw new TypeError('Do not know how to serialize a BigInt');
    }
    if (type !== 'object') {
        throw new TypeError('Value is not JSON serializable');
    }

    if (ancestors.has(value)) {
        throw new TypeError('Converting circular structure to JSON');
    }
    ancestors.add(value);

    if (Array.isArray(value)) {
        const len = value.length;
        hasher.pushWord(TAG_ARRAY_START);
        hasher.pushWord(len);
        for (let i = 0; i < len; i += 1) {
            const elem = resolveJsonValue(value[i], i);
            if (isOmittedJsonValue(elem)) {
                hasher.pushWord(TAG_NULL);
            } else {
                writeCanonicalJsonValue(hasher, elem, ancestors);
            }
        }
        hasher.pushWord(TAG_ARRAY_END);
    } else {
        const keys = Object.keys(value).sort();
        hasher.pushWord(TAG_OBJECT_START);
        let emittedCount = 0;
        for (const propKey of keys) {
            const propVal = resolveJsonValue(value[propKey], propKey);
            if (isOmittedJsonValue(propVal)) continue;
            emittedCount += 1;
            hasher.pushWord(TAG_KEY);
            hasher.pushString(propKey);
            writeCanonicalJsonValue(hasher, propVal, ancestors);
        }
        hasher.pushWord(TAG_OBJECT_END);
        hasher.pushWord(emittedCount);
    }

    ancestors.delete(value);
}

/**
 * Compute a deterministic, key-order-insensitive 128-bit streaming canonical JSON digest
 * (32 lowercase hex chars) without cloning or materializing serialized JSON strings.
 * @param {any} value
 * @returns {string}
 */
export function digestCanonicalJsonValue(value) {
    const hasher = new CanonicalJsonHasher();
    const resolved = resolveJsonValue(value, '');
    writeCanonicalJsonValue(hasher, resolved, new Set());
    return hasher.finish();
}

/**
 * Compute deterministic, key-order-insensitive 128-bit digests for each partitioned section.
 * @param {Record<SettingsSectionKey, Record<string, any>>} sections
 * @returns {Record<SettingsSectionKey, string>}
 */
export function digestSettingsSections(sections) {
    /** @type {Record<string, string>} */
    const digests = {};
    for (const key of SETTINGS_SECTION_KEYS) {
        digests[key] = digestCanonicalJsonValue(sections[key] ?? {});
    }
    return /** @type {Record<SettingsSectionKey, string>} */ (digests);
}

/** @param {string | Iterable<string> | null | undefined} sectionHint @returns {SettingsSectionKey[] | null} */
function normalizeSectionHint(sectionHint) {
    if (!sectionHint) return null;
    const rawList = typeof sectionHint === 'string' ? [sectionHint] : Array.from(sectionHint);
    if (rawList.length === 0) return null;
    /** @type {SettingsSectionKey[]} */
    const valid = [];
    for (const item of rawList) {
        const key = /** @type {SettingsSectionKey} */ (item);
        // Fail-safe: any unknown key falls back to full-section inspection so a typo never skips a dirty section.
        if (!SETTINGS_SECTION_KEYS.includes(key)) return null;
        if (!valid.includes(key)) valid.push(key);
    }
    return valid;
}

/**
 * Compare partitioned sections against the last baseline digests, returning ONLY the dirty
 * section keys and the updated digest map without allocating serialized copies.
 * When `sectionHint` is provided and `baselineDigests` is complete, non-hinted sections
 * are never traversed and their baseline digests are carried forward verbatim.
 * @param {Record<SettingsSectionKey, Record<string, any>>} nextSections
 * @param {Partial<Record<SettingsSectionKey, string>> | null | undefined} baselineDigests
 * @param {string | Iterable<string> | null} [sectionHint]
 * @returns {{ dirtyKeys: SettingsSectionKey[]; nextDigests: Record<SettingsSectionKey, string> }}
 */
export function diffDirtySections(nextSections, baselineDigests, sectionHint = null) {
    const hinted = normalizeSectionHint(sectionHint);
    const hasCompleteBaseline = Boolean(
        baselineDigests && SETTINGS_SECTION_KEYS.every(key => typeof baselineDigests[key] === 'string'),
    );
    const keysToInspect = hinted && hasCompleteBaseline ? hinted : SETTINGS_SECTION_KEYS;
    /** @type {SettingsSectionKey[]} */
    const dirtyKeys = [];
    /** @type {Record<string, string>} */
    const nextDigests = {};
    if (hasCompleteBaseline && baselineDigests) {
        for (const key of SETTINGS_SECTION_KEYS) {
            nextDigests[key] = /** @type {string} */ (baselineDigests[key]);
        }
    }

    for (const key of keysToInspect) {
        const digest = digestCanonicalJsonValue(nextSections[key] ?? {});
        nextDigests[key] = digest;
        if (!baselineDigests || baselineDigests[key] !== digest) {
            dirtyKeys.push(key);
        }
    }
    return {
        dirtyKeys,
        nextDigests: /** @type {Record<SettingsSectionKey, string>} */ (nextDigests),
    };
}
