// @ts-check

import { createActionHandle, isPlainObject } from './api-helpers.js';

const MAX_RUN_PRUNE_DETAIL_LIMIT = 1000;
const MAX_AGENT_RETENTION_KEEP_RUNS = 10000;

/**
 * @typedef {import('../context/types.js').TauriMainContext['safeInvoke']} SafeInvoke
 * @typedef {'plan_run_prune' | 'apply_run_prune'} RunPruneAction
 * @typedef {Partial<TauriTavernAgentRunRetentionSettings> & {
 *   auto_prune_enabled?: boolean;
 *   keep_recent_terminal_runs?: number;
 *   keep_full_recent_runs?: number;
 * }} RetentionSettingsPatchInput
 * @typedef {{
 *   retention?: TauriTavernAgentRunPruneRetention | TauriTavernAgentRunRetentionSettings;
 *   detailLimit?: number;
 *   detail_limit?: number;
 * }} RunPruneInput
 */

/**
 * @param {{ safeInvoke: SafeInvoke }} deps
 * @returns {TauriTavernAgentRetentionApi}
 */
export function createAgentRunRetentionApi({ safeInvoke }) {
    const runHandle = createActionHandle(
        /** @type {(command: string, args?: any) => Promise<any>} */ (safeInvoke),
        'agent_run_handle',
    );

    async function readRetentionSettings() {
        const settings = await safeInvoke('get_tauritavern_settings');
        return normalizeRetentionSettings(settings?.agent?.retention);
    }

    /** @param {RetentionSettingsPatchInput} [input] */
    async function updateRetentionSettings(input = {}) {
        const retention = normalizeRetentionSettingsPatch(input);
        if (Object.keys(retention).length === 0) {
            throw new Error('Agent retention update cannot be empty');
        }

        const settings = await safeInvoke('update_tauritavern_settings', {
            dto: {
                agent: {
                    retention: toSettingsRetentionPatch(retention),
                },
            },
        });
        return normalizeRetentionSettings(settings?.agent?.retention);
    }

    /**
     * @param {RunPruneAction} action
     * @param {string} actionName
     * @param {RunPruneInput} [input]
     */
    async function invokeRunPrune(action, actionName, input = {}) {
        if (!isPlainObject(input)) {
            throw new Error(`Agent ${actionName} input must be an object`);
        }

        const retention = input.retention == null
            ? undefined
            : normalizeRetentionSettings(input.retention);
        const detailLimit = normalizeRunPruneDetailLimit(input.detailLimit ?? input.detail_limit);

        return runHandle(action, {
            ...(retention ? { retention: toRunPruneRetention(retention) } : {}),
            ...(detailLimit == null ? {} : { detailLimit }),
        });
    }

    return {
        readSettings: readRetentionSettings,
        updateSettings: updateRetentionSettings,
        planPrune: (input = {}) => invokeRunPrune('plan_run_prune', 'planRunPrune', input),
        applyPrune: (input = {}) => invokeRunPrune('apply_run_prune', 'applyRunPrune', input),
    };
}

const RETENTION_FIELDS = /** @type {const} */ ([
    { key: 'autoPruneEnabled', snakeKey: 'auto_prune_enabled', normalize: normalizeRetentionAutoPrune, fallback: false },
    { key: 'keepRecentTerminalRuns', snakeKey: 'keep_recent_terminal_runs', normalize: normalizeRetentionRunCount, fallback: undefined },
    { key: 'keepFullRecentRuns', snakeKey: 'keep_full_recent_runs', normalize: normalizeRetentionRunCount, fallback: undefined },
]);

/**
 * @param {unknown} value
 * @param {{ label: string; partial: boolean }} options
 * @returns {Partial<TauriTavernAgentRunRetentionSettings>}
 */
function normalizeRetentionRecord(value, { label, partial }) {
    if (!isPlainObject(value)) {
        throw new Error(`${label} must be an object`);
    }

    /** @type {Partial<TauriTavernAgentRunRetentionSettings>} */
    const result = {};
    for (const field of RETENTION_FIELDS) {
        if (partial
            && !Object.prototype.hasOwnProperty.call(value, field.key)
            && !Object.prototype.hasOwnProperty.call(value, field.snakeKey)) {
            continue;
        }
        const raw = value[field.key] ?? value[field.snakeKey];
        const fieldValue = partial ? raw : (raw ?? field.fallback);
        if (field.key === 'autoPruneEnabled') {
            result.autoPruneEnabled = field.normalize(fieldValue, field.key);
        } else {
            result[field.key] = field.normalize(fieldValue, field.key);
        }
    }

    if (result.keepRecentTerminalRuns != null
        && result.keepFullRecentRuns != null
        && result.keepFullRecentRuns > result.keepRecentTerminalRuns) {
        throw new Error('keepFullRecentRuns must be less than or equal to keepRecentTerminalRuns');
    }
    return result;
}

/**
 * @param {unknown} value
 * @returns {TauriTavernAgentRunRetentionSettings}
 */
function normalizeRetentionSettings(value) {
    return /** @type {TauriTavernAgentRunRetentionSettings} */ (
        normalizeRetentionRecord(value, { label: 'Agent retention settings', partial: false })
    );
}

/**
 * @param {unknown} value
 * @returns {Partial<TauriTavernAgentRunRetentionSettings>}
 */
function normalizeRetentionSettingsPatch(value) {
    return normalizeRetentionRecord(value, { label: 'Agent retention settings update', partial: true });
}

/**
 * @param {unknown} value
 * @param {string} label
 * @returns {boolean}
 */
function normalizeRetentionAutoPrune(value, label) {
    if (typeof value !== 'boolean') {
        throw new Error(`${label} must be a boolean`);
    }
    return value;
}

/**
 * @param {unknown} value
 * @param {string} label
 * @returns {number}
 */
function normalizeRetentionRunCount(value, label) {
    if (value == null || value === '') {
        throw new Error(`${label} is required`);
    }
    const count = Number(value);
    if (!Number.isInteger(count) || count < 0 || count > MAX_AGENT_RETENTION_KEEP_RUNS) {
        throw new Error(`${label} must be an integer between 0 and ${MAX_AGENT_RETENTION_KEEP_RUNS}`);
    }
    return count;
}

/**
 * @param {unknown} value
 * @returns {number | undefined}
 */
function normalizeRunPruneDetailLimit(value) {
    if (value == null) {
        return undefined;
    }
    const limit = Number(value);
    if (!Number.isInteger(limit) || limit < 0 || limit > MAX_RUN_PRUNE_DETAIL_LIMIT) {
        throw new Error(`detailLimit must be an integer between 0 and ${MAX_RUN_PRUNE_DETAIL_LIMIT}`);
    }
    return limit;
}

/** @param {Partial<TauriTavernAgentRunRetentionSettings>} retention */
function toSettingsRetentionPatch(retention) {
    return {
        ...(retention.autoPruneEnabled == null ? {} : {
            auto_prune_enabled: retention.autoPruneEnabled,
        }),
        ...(retention.keepRecentTerminalRuns == null ? {} : {
            keep_recent_terminal_runs: retention.keepRecentTerminalRuns,
        }),
        ...(retention.keepFullRecentRuns == null ? {} : {
            keep_full_recent_runs: retention.keepFullRecentRuns,
        }),
    };
}

/**
 * @param {TauriTavernAgentRunRetentionSettings} retention
 * @returns {TauriTavernAgentRunPruneRetention}
 */
function toRunPruneRetention(retention) {
    return {
        keepRecentTerminalRuns: retention.keepRecentTerminalRuns,
        keepFullRecentRuns: retention.keepFullRecentRuns,
    };
}
