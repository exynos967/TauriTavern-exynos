// @ts-check

import {
    createActionHandle,
    isPlainObject,
    normalizeGenerationType,
    normalizeOptionalString,
    requireNonEmptyString,
    requirePlainObject,
} from './api-helpers.js';
import { buildPromptAssemblySnapshot } from './agent-prompt-assembly.js';
import { materializeCurrentPromptSnapshot } from './agent-prompt-snapshot.js';

/**
 * @param {{ safeInvoke: (command: string, args?: any) => Promise<any> }} deps
 */
export function createPromptAssemblyApi({ safeInvoke }) {
    const profileHandle = createActionHandle(safeInvoke, 'agent_profile_handle');

    async function prepare(input = {}) {
        const dto = normalizePreparePromptAssemblyInput(input);
        return profileHandle('prepare_prompt_assembly', dto);
    }

    async function buildCurrentModelConnectionSnapshot(input = {}) {
        const dto = normalizeBuildCurrentModelConnectionSnapshotInput(input);
        const result = await profileHandle('build_current_model_connection_snapshot', dto);
        return requirePlainObject(
            result?.currentModelConnection ?? result?.current_model_connection,
            'agent.current_model_connection_snapshot_invalid: backend did not return currentModelConnection',
        );
    }

    async function applyCurrentModelConnectionSnapshot(input = {}) {
        const dto = normalizeApplyCurrentModelConnectionSnapshotInput(input);
        const result = await profileHandle('apply_current_model_connection_snapshot', dto);
        return requirePlainObject(
            result?.settings,
            'agent.current_model_connection_settings_invalid: backend did not return settings',
        );
    }

    return {
        prepare,
        buildSnapshot: buildPromptAssemblySnapshot,
        buildCurrentModelConnectionSnapshot,
        applyCurrentModelConnectionSnapshot,
    };
}

export async function assemblePromptSnapshotForProfile({
    generationType,
    profileId,
    jsonSchema,
    promptSnapshotResult,
    promptAssembly,
}) {
    const { frozenRunInputSnapshot } = promptSnapshotResult;
    const prepared = await promptAssembly.prepare({
        profileId,
        generationType,
        frozenRunInputSnapshot,
        jsonSchema,
    });
    if (prepared.mode === 'currentPromptSnapshot') {
        return materializeCurrentPromptSnapshot(promptSnapshotResult);
    }
    if (prepared.mode !== 'frontendPromptAssembly') {
        throw new Error('agent.prompt_assembly_mode_invalid: prepare_agent_prompt_assembly returned an unsupported mode');
    }

    const assembled = await promptAssembly.buildSnapshot(prepared.request);
    return {
        promptSnapshot: assembled.promptSnapshot,
        frozenRunInputSnapshot: assembled.frozenRunInputSnapshot,
        generationIntent: {
            ...assembled.generationIntent,
            parentSource: promptSnapshotResult.generationIntent.source,
            promptAssembly: prepared.assembly,
        },
    };
}

function normalizePreparePromptAssemblyInput(input) {
    if (!isPlainObject(input)) {
        throw new Error('agent.prompt_assembly_input_invalid: input must be an object');
    }

    const generationType = normalizeGenerationType(input.generationType ?? input.generation_type);
    const frozenRunInputSnapshot = input.frozenRunInputSnapshot ?? input.frozen_run_input_snapshot;
    if (!isPlainObject(frozenRunInputSnapshot)) {
        throw new Error('agent.frozen_run_input_snapshot_required: FrozenRunInputSnapshot must be an object');
    }
    const profileId = normalizeOptionalString(input.profileId ?? input.profile_id);

    return {
        ...(profileId ? { profileId } : {}),
        generationType,
        frozenRunInputSnapshot,
        jsonSchema: input.jsonSchema ?? input.json_schema ?? null,
    };
}

function normalizeBuildCurrentModelConnectionSnapshotInput(input) {
    if (!isPlainObject(input)) {
        throw new Error('agent.current_model_connection_input_invalid: input must be an object');
    }
    const settings = requirePlainObject(input.settings, 'settings');
    const model = requireNonEmptyString(input.model, 'model');
    const secretId = normalizeOptionalString(input.secretId ?? input.secret_id);

    return {
        settings,
        model,
        ...(secretId ? { secretId } : {}),
    };
}

function normalizeApplyCurrentModelConnectionSnapshotInput(input) {
    if (!isPlainObject(input)) {
        throw new Error('agent.current_model_connection_apply_input_invalid: input must be an object');
    }
    return {
        settings: requirePlainObject(input.settings, 'settings'),
        currentModelConnection: requirePlainObject(
            input.currentModelConnection ?? input.current_model_connection,
            'currentModelConnection',
        ),
    };
}
