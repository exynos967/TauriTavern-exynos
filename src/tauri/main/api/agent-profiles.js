// @ts-check

import { emitAgentProfilesChanged } from '../../../scripts/tauritavern/agent/agent-profile-events.js';
import {
    createActionHandle,
    isPlainObject,
    normalizeOptionalString,
    requireNonEmptyString,
} from './api-helpers.js';

/**
 * @typedef {import('../context/types.js').TauriMainContext['safeInvoke']} SafeInvoke
 * @typedef {string | { profileId?: string | null | undefined; profile_id?: string | null | undefined }} AgentProfileIdInput
 */

/**
 * @param {{ safeInvoke: SafeInvoke }} deps
 * @returns {TauriTavernAgentProfilesApi}
 */
export function createAgentProfilesApi({ safeInvoke }) {
    const profileHandle = createActionHandle(
        /** @type {(command: string, args?: any) => Promise<any>} */ (safeInvoke),
        'agent_profile_handle',
    );

    async function listProfiles() {
        return profileHandle('list_profiles');
    }

    /** @param {AgentProfileIdInput} input */
    async function loadProfile(input) {
        const profileId = requireProfileId(extractProfileId(input));
        return profileHandle('load_profile', { profileId });
    }

    /** @param {AgentProfileIdInput} input */
    async function diagnoseProfile(input) {
        const profileId = requireProfileId(extractProfileId(input));
        return profileHandle('diagnose_profile', { profileId });
    }

    /** @param {AgentProfileIdInput} [input] */
    async function resolveSystemPrompt(input = {}) {
        const profileId = normalizeOptionalString(extractProfileId(input));
        return profileHandle('resolve_system_prompt', {
            ...(profileId ? { profileId } : {}),
        });
    }

    /** @param {{ from: TauriTavernAgentPresetRef; to: TauriTavernAgentPresetRef }} input */
    async function retargetPresetRefs(input) {
        if (!isPlainObject(input)) {
            throw new Error('agent.profile_preset_retarget_input_invalid: retarget input must be an object');
        }
        const from = normalizeRetargetPresetRef(input.from, 'from');
        const to = normalizeRetargetPresetRef(input.to, 'to');
        const result = await profileHandle('retarget_preset_refs', { from, to });
        emitAgentProfilesChanged();
        return result;
    }

    /** @param {TauriTavernAgentProfileDefinition | { profile: TauriTavernAgentProfileDefinition }} input */
    async function saveProfile(input) {
        const profile = isPlainObject(input) && 'profile' in input && input.profile != null
            ? input.profile
            : input;
        if (!isPlainObject(profile)) {
            throw new Error('agent.profile_required: profile must be an object');
        }
        const result = await profileHandle('save_profile', { profile });
        emitAgentProfilesChanged();
        return result;
    }

    /** @param {AgentProfileIdInput} input */
    async function deleteProfile(input) {
        const profileId = requireProfileId(extractProfileId(input));
        const result = await profileHandle('delete_profile', { profileId });
        emitAgentProfilesChanged();
        return result;
    }

    /** @param {{ profileId?: string; profile_id?: string; action: 'delete' | 'normalizeIdentity' }} input */
    async function repairProfileFile(input) {
        if (!isPlainObject(input)) {
            throw new Error('agent.profile_repair_input_invalid: repair input must be an object');
        }
        const profileId = requireProfileId(input.profileId ?? input.profile_id);
        const action = normalizeProfileFileRepairAction(input.action);
        const result = await profileHandle('repair_profile_file', { profileId, action });
        emitAgentProfilesChanged();
        return result;
    }

    return {
        list: listProfiles,
        load: loadProfile,
        diagnose: diagnoseProfile,
        resolveSystemPrompt,
        retargetPresetRefs,
        save: saveProfile,
        delete: deleteProfile,
        repairFile: repairProfileFile,
    };
}

/** @param {unknown} input */
function extractProfileId(input) {
    if (typeof input === 'object' && input !== null) {
        const record = /** @type {Record<string, unknown>} */ (input);
        return record.profileId ?? record.profile_id;
    }
    return input;
}

/**
 * @param {unknown} value
 * @param {string} label
 * @returns {TauriTavernAgentPresetRef}
 */
function normalizeRetargetPresetRef(value, label) {
    if (!isPlainObject(value)) {
        throw new Error(`agent.profile_preset_retarget_${label}_invalid: ${label} must be an object`);
    }
    const apiId = normalizeOptionalString(value.apiId ?? value.api_id);
    const name = normalizeOptionalString(value.name);
    if (!apiId || !name) {
        throw new Error(`agent.profile_preset_retarget_${label}_invalid: ${label} requires apiId and name`);
    }
    return { apiId, name };
}

/** @param {unknown} value */
function requireProfileId(value) {
    return requireNonEmptyString(value, 'profileId');
}

/**
 * @param {unknown} value
 * @returns {'delete' | 'normalizeIdentity'}
 */
function normalizeProfileFileRepairAction(value) {
    const action = String(value || '').trim();
    if (action !== 'delete' && action !== 'normalizeIdentity') {
        throw new Error('agent.profile_repair_action_invalid: repair action must be delete or normalizeIdentity');
    }
    return action;
}
