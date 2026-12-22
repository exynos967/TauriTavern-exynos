import { createByteCommits } from './byte-commit.js';
import { settingsRevision } from '../commands/read.js';
import { personaProjection, personaRecords } from '/tauri/main/kernel/persona-projection.js';
import { SETTINGS_SECTION_KEYS, mergeSettingsSections } from './settings-sections.js';

const VALID_SECTION_KEYS = new Set(SETTINGS_SECTION_KEYS);

export function createSettingsChunkedCommitDomain({ json, request }) {
    const commits = createByteCommits();
    return {
        begin: ({ expectedRevision }) => commits.begin({ expectedRevision }),
        append: commits.append,
        finish: args => {
            const { metadata: { expectedRevision }, text } = commits.finish(args);
            const current = json('/api/settings/get');
            const revision = settingsRevision(current.settings);
            if (expectedRevision != null && (expectedRevision.hash_algorithm !== revision.hash_algorithm
                    || expectedRevision.settings_hash !== revision.settings_hash)) {
                throw { Conflict: 'Settings changed. Reload before saving again.' };
            }
            const payload = JSON.parse(text);
            const personas = { ...personaRecords(JSON.parse(current.settings)), ...personaRecords(payload) };
            payload.power_user = { ...payload.power_user, ...personaProjection(personas) };
            request('/api/settings/save', JSON.stringify(payload));
            return { result: 'ok', tauritavern_settings_revision: settingsRevision(json('/api/settings/get').settings), persona_errors: {} };
        },
        abort: commits.abort,
    };
}

export function createSettingsCommits({ json, request }) {
    return {
        commit_settings_sections: ({ request: sectionReq }) => {
            const sections = sectionReq?.sections ?? {};
            const expectedSectionHashes = sectionReq?.expectedSectionHashes;
            const personaUpdates = sectionReq?.personaUpdates ?? null;

            if (!expectedSectionHashes || typeof expectedSectionHashes !== 'object' || Array.isArray(expectedSectionHashes)) {
                throw { BadRequest: 'expectedSectionHashes is required for commit_settings_sections' };
            }

            for (const key of [...Object.keys(sections), ...Object.keys(expectedSectionHashes)]) {
                if (!VALID_SECTION_KEYS.has(key)) {
                    throw { BadRequest: `Unknown settings section: ${key}` };
                }
            }

            const current = json('/api/settings/get');
            const currentSettings = JSON.parse(current.settings);
            const currentRevision = settingsRevision(current.settings);

            for (const sectionName of Object.keys(sections)) {
                const expectedHash = expectedSectionHashes[sectionName];
                if (typeof expectedHash !== 'string' || !expectedHash.trim()) {
                    throw {
                        BadRequest: `Missing or empty expectedSectionHashes entry for settings section '${sectionName}'`,
                    };
                }
                if (expectedHash !== currentRevision.section_hashes[sectionName]) {
                    throw {
                        Conflict: `Settings section '${sectionName}' changed since it was loaded`,
                    };
                }
            }

            const merged = mergeSettingsSections(currentSettings, sections);
            const existingPersonas = personaRecords(currentSettings);
            const updatedPersonas = personaUpdates && typeof personaUpdates === 'object' && !Array.isArray(personaUpdates)
                ? { ...existingPersonas, ...personaUpdates }
                : existingPersonas;
            merged.power_user = { ...(merged.power_user ?? {}), ...personaProjection(updatedPersonas) };

            request('/api/settings/save', JSON.stringify(merged));
            return {
                result: 'ok',
                tauritavern_settings_revision: settingsRevision(json('/api/settings/get').settings),
                persona_errors: {},
            };
        },
    };
}

/**
 * Handles global-variable actions for mock `chat_state_handle` (`get_global_variables`,
 * `set_global_variables`, and literal top-level `patch_global_variables`).
 */
export function handleChatStateGlobalVariables({ json, request }, actionRequest) {
    const action = actionRequest?.action;
    if (action === 'get_global_variables') {
        const parsed = JSON.parse(json('/api/settings/get').settings);
        return structuredClone(parsed?.extension_settings?.variables?.global ?? {});
    }
    if (action === 'set_global_variables') {
        const current = json('/api/settings/get');
        const previous = settingsRevision(current.settings);
        const parsed = JSON.parse(current.settings);
        parsed.extension_settings ??= {};
        parsed.extension_settings.variables ??= {};
        parsed.extension_settings.variables.global = structuredClone(actionRequest.variables ?? {});
        request('/api/settings/save', JSON.stringify(parsed));
        const next = settingsRevision(json('/api/settings/get').settings);
        return { previous, current: next };
    }
    if (action === 'patch_global_variables') {
        const current = json('/api/settings/get');
        const previous = settingsRevision(current.settings);
        const parsed = JSON.parse(current.settings);
        parsed.extension_settings ??= {};
        parsed.extension_settings.variables ??= {};
        const live = (parsed.extension_settings.variables.global && typeof parsed.extension_settings.variables.global === 'object' && !Array.isArray(parsed.extension_settings.variables.global))
            ? { ...parsed.extension_settings.variables.global }
            : {};
        for (const key of Array.isArray(actionRequest.delete) ? actionRequest.delete : []) {
            delete live[String(key)];
        }
        if (actionRequest.set && typeof actionRequest.set === 'object' && !Array.isArray(actionRequest.set)) {
            for (const [key, value] of Object.entries(actionRequest.set)) {
                Object.defineProperty(live, key, {
                    value: structuredClone(value),
                    writable: true,
                    enumerable: true,
                    configurable: true,
                });
            }
        }
        parsed.extension_settings.variables.global = live;
        request('/api/settings/save', JSON.stringify(parsed));
        const next = settingsRevision(json('/api/settings/get').settings);
        const transition = { previous, current: next };
        return { previous, current: next, transition, variables: structuredClone(live) };
    }
    return undefined;
}
