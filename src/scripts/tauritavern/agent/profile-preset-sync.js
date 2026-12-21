// @ts-check

/**
 * @param {unknown} value
 * @param {string} label
 */
function requireNonEmptyString(value, label) {
    const text = String(value || '').trim();
    if (!text) {
        throw new Error(`${label} is required`);
    }
    return text;
}

/**
 * @param {{ apiId: string; oldName: string; newName: string }} input
 */
function normalizePresetRenameInput({ apiId, oldName, newName }) {
    const normalizedApiId = requireNonEmptyString(apiId, 'apiId');
    const normalizedOldName = requireNonEmptyString(oldName, 'oldName');
    const normalizedNewName = requireNonEmptyString(newName, 'newName');
    if (normalizedOldName === normalizedNewName) {
        return null;
    }
    return { apiId: normalizedApiId, oldName: normalizedOldName, newName: normalizedNewName };
}

/**
 * @param {{ apiId: string; oldName: string; newName: string }} input
 */
export async function retargetAgentProfilesAfterPresetRename(input) {
    const host = window.__TAURITAVERN__;
    if (!host) {
        return null;
    }
    const profilesApi = host.api?.agent?.profiles;
    if (!profilesApi || typeof profilesApi.retargetPresetRefs !== 'function') {
        throw new Error('TauriTavern Agent Profile API retargetPresetRefs is unavailable');
    }

    const normalized = normalizePresetRenameInput(input);
    if (!normalized) {
        return null;
    }

    return profilesApi.retargetPresetRefs({
        from: { apiId: normalized.apiId, name: normalized.oldName },
        to: { apiId: normalized.apiId, name: normalized.newName },
    });
}

/**
 * @param {{ apiId: string; oldName: string; newName: string }} input
 */
export async function retargetPresetSkillsAfterRename(input) {
    const host = window.__TAURITAVERN__;
    if (!host) {
        return;
    }
    const skillApi = host.api?.skill;
    if (!skillApi || typeof skillApi.retargetScope !== 'function') {
        throw new Error('TauriTavern Skill API retargetScope is unavailable');
    }

    const normalized = normalizePresetRenameInput(input);
    if (!normalized) {
        return;
    }

    await skillApi.retargetScope({
        fromScope: { kind: 'preset', apiId: normalized.apiId, name: normalized.oldName },
        toScope: { kind: 'preset', apiId: normalized.apiId, name: normalized.newName },
    });
}
