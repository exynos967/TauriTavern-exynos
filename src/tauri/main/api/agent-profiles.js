// @ts-check

import { emitAgentProfilesChanged } from '../../../scripts/tauritavern/agent/agent-profile-events.js';

/**
 * @param {{ safeInvoke: (command: string, args?: any) => Promise<any> }} deps
 */
export function createAgentProfilesApi({ safeInvoke }) {
    const profileHandle = (action, dto) => safeInvoke('agent_profile_handle', {
        request: dto === undefined ? { action } : { action, dto },
    });

    async function listProfiles() {
        return profileHandle('list_profiles');
    }

    async function loadProfile(input) {
        const profileId = requireProfileId(input?.profileId ?? input?.profile_id ?? input);
        return profileHandle('load_profile', { profileId });
    }

    async function diagnoseProfile(input) {
        const profileId = requireProfileId(input?.profileId ?? input?.profile_id ?? input);
        return profileHandle('diagnose_profile', { profileId });
    }

    async function resolveSystemPrompt(input = {}) {
        const profileId = normalizeOptionalString(input?.profileId ?? input?.profile_id ?? input);
        return profileHandle('resolve_system_prompt', {
            ...(profileId ? { profileId } : {}),
        });
    }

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

    async function saveProfile(input) {
        const profile = input?.profile ?? input;
        if (!isPlainObject(profile)) {
            throw new Error('agent.profile_required: profile must be an object');
        }
        const result = await profileHandle('save_profile', { profile });
        emitAgentProfilesChanged();
        return result;
    }

    async function deleteProfile(input) {
        const profileId = requireProfileId(input?.profileId ?? input?.profile_id ?? input);
        const result = await profileHandle('delete_profile', { profileId });
        emitAgentProfilesChanged();
        return result;
    }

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

function requireProfileId(value) {
    const profileId = String(value || '').trim();
    if (!profileId) {
        throw new Error('profileId is required');
    }
    return profileId;
}

function normalizeProfileFileRepairAction(value) {
    const action = String(value || '').trim();
    if (action !== 'delete' && action !== 'normalizeIdentity') {
        throw new Error('agent.profile_repair_action_invalid: repair action must be delete or normalizeIdentity');
    }
    return action;
}

function normalizeOptionalString(value) {
    if (value == null || value === '') {
        return undefined;
    }
    const text = String(value).trim();
    return text || undefined;
}

function isPlainObject(value) {
    return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}
