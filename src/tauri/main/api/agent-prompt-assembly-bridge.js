// @ts-check

import {
    TERMINAL_EVENTS,
    createActionHandle,
    reportAsyncError,
    requireNonEmptyString,
    requirePlainObject,
    requireRunId,
} from './api-helpers.js';

/** @typedef {(command: string, args?: any) => Promise<any>} SafeInvoke */
/** @typedef {{ runId: string; resolvedAssemblyIds: Set<string>; stop: (() => void) | null }} AssemblyBridgeState */

/** @type {Map<string, AssemblyBridgeState>} */
const activePromptAssemblyBridges = new Map();

/** @param {{ runId: string; safeInvoke: SafeInvoke; promptAssembly: TauriTavernAgentPromptAssemblyApi; subscribe: TauriTavernAgentApi['subscribe'] }} deps */
export function attachHostPromptAssemblyBridge({ runId, safeInvoke, promptAssembly, subscribe }) {
    const normalizedRunId = requireRunId(runId);
    if (activePromptAssemblyBridges.has(normalizedRunId)) {
        return activePromptAssemblyBridges.get(normalizedRunId);
    }
    if (typeof promptAssembly?.buildSnapshot !== 'function') {
        throw new Error('agent.prompt_assembly_api_unavailable: promptAssembly.buildSnapshot is required');
    }

    /** @type {AssemblyBridgeState} */
    const state = {
        runId: normalizedRunId,
        resolvedAssemblyIds: new Set(),
        stop: null,
    };
    const stop = subscribe(normalizedRunId, (event) => {
        if (event?.type === 'prompt_assembly_requested') {
            void handlePromptAssemblyRequested({
                state,
                event,
                safeInvoke,
                promptAssembly,
            }).catch(reportAsyncError);
            return;
        }

        if (TERMINAL_EVENTS.has(event?.type)) {
            detachHostPromptAssemblyBridge(normalizedRunId);
        }
    }, { onError: reportAsyncError });

    state.stop = stop;
    activePromptAssemblyBridges.set(normalizedRunId, state);
    return state;
}

/** @param {string} runId */
function detachHostPromptAssemblyBridge(runId) {
    const normalizedRunId = requireRunId(runId);
    const state = activePromptAssemblyBridges.get(normalizedRunId);
    if (!state) {
        return;
    }
    activePromptAssemblyBridges.delete(normalizedRunId);
    if (typeof state.stop === 'function') {
        state.stop();
    }
}

/** @param {{ state: AssemblyBridgeState; event: TauriTavernAgentRunEvent; safeInvoke: SafeInvoke; promptAssembly: TauriTavernAgentPromptAssemblyApi }} input */
async function handlePromptAssemblyRequested({ state, event, safeInvoke, promptAssembly }) {
    const runHandle = createActionHandle(safeInvoke, 'agent_run_handle');
    const payload = event?.payload || {};
    const assemblyId = requireNonEmptyString(payload?.assemblyId, 'assemblyId');
    if (state.resolvedAssemblyIds.has(assemblyId)) {
        return;
    }
    state.resolvedAssemblyIds.add(assemblyId);

    try {
        const request = await readPromptAssemblyRequest({ runHandle, runId: state.runId, assemblyId });
        if (request === null) return;
        const assembled = await promptAssembly.buildSnapshot(request);
        await runHandle('resolve_prompt_assembly', {
            runId: state.runId,
            assemblyId,
            promptSnapshot: assembled.promptSnapshot,
            frozenRunInputSnapshot: assembled.frozenRunInputSnapshot,
            generationIntent: assembled.generationIntent,
            assembly: assembled.assembly,
        });
    } catch (error) {
        await runHandle('resolve_prompt_assembly', {
            runId: state.runId,
            assemblyId,
            error: String(/** @type {any} */ (error)?.message ?? error),
        });
    }
}

/** @param {{ runHandle: ReturnType<typeof createActionHandle>; runId: string; assemblyId: string }} input */
async function readPromptAssemblyRequest({ runHandle, runId, assemblyId }) {
    const request = await runHandle('read_prompt_assembly_request', {
        runId,
        assemblyId,
    });
    if (request === null) return null;
    return requirePlainObject(
        request,
        'agent.prompt_assembly_request_invalid: pending prompt assembly request',
    );
}
