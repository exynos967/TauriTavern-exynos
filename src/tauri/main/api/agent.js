// @ts-check

import { attachHostCommitBridge, settleHostCommitBridge } from './agent-chat-commit-bridge.js';
import { resolveRequiredChatIdentity, resolveStableChatId } from './agent-chat-identity.js';
import {
    createActionHandle,
    isPlainObject,
    normalizeGenerationType,
    normalizeOptionalString,
} from './api-helpers.js';
import { createAgentProfilesApi } from './agent-profiles.js';
import { createSharedRunEventSubscribe } from './agent-run-event-subscription.js';
import { createAgentRunLiveSubscribe } from './agent-run-live-subscription.js';
import { normalizeAgentRunOptions } from './agent-run-options.js';
import { createAgentRunRuntimeApi } from './agent-run-runtime.js';
import { createAgentSessionsApi } from './agent-sessions.js';
import { createAgentToolsApi } from './agent-tools.js';
import { confirmEmptyAgentPersist } from '../adapters/st/agent-empty-persist-popup.js';
import { DEFAULT_AGENT_PROFILE_ID } from '../../../scripts/tauritavern/agent/agent-system-settings.js';
import { ensureModelTargetLlmConnectionForProfile } from '../../../scripts/tauritavern/agent/model-target-llm-connection.js';
import { restoreHostPresentation } from './agent-chat-presentation-checkpoint.js';

/**
 * @typedef {{ kind: 'character'; characterId: string; fileName: string }} CharacterChatRef
 * @typedef {{ kind: 'group'; chatId: string }} GroupChatRef
 * @typedef {CharacterChatRef | GroupChatRef} ChatRef
 * @typedef {import('../context/types.js').TauriMainContext['safeInvoke']} SafeInvoke
 * @typedef {import('./agent-chat-commit-bridge.js').HostCommitBridgeState} HostCommitBridgeState
 * @typedef {import('./agent-chat-message.js').HostChatScript} HostChatScript
 * @typedef {import('./agent-chat-presentation-checkpoint.js').RestoredHostPresentation} RestoredHostPresentation
 * @typedef {{
 *   presentation?: TauriTavernAgentRunPresentation | undefined;
 *   stream?: boolean | undefined;
 *   startWithEmptyPersist?: boolean | undefined;
 *   hostPresentation?: boolean | undefined;
 *   [key: string]: unknown;
 * }} AgentRunOptionsInput
 * @typedef {{
 *   chatRef?: TauriTavernChatRef | undefined;
 *   stableChatId?: string | undefined;
 *   generationType?: string | undefined;
 *   profileId?: string | null | undefined;
 *   profile_id?: string | null | undefined;
 *   persistBaseStateId?: string | null | undefined;
 *   promptSnapshot?: unknown;
 *   frozenRunInputSnapshot?: unknown;
 *   generationIntent?: unknown;
 *   presentation?: TauriTavernAgentRunPresentation | undefined;
 *   evaluateEjs?: boolean | undefined;
 *   options?: AgentRunOptionsInput | undefined;
 * }} StartPromptSnapshotRunInput
 * @typedef {{
 *   chatRef?: TauriTavernChatRef | undefined;
 *   stableChatId?: string | undefined;
 *   generationType?: string | undefined;
 *   generateOptions?: Record<string, unknown> | undefined;
 *   profileId?: string | null | undefined;
 *   persistBaseStateId?: string | null | undefined;
 *   generationIntent?: unknown;
 *   presentation?: TauriTavernAgentRunPresentation | undefined;
 *   options?: AgentRunOptionsInput | undefined;
 * }} StartLegacyGenerateRunInput
 * @typedef {{
 *   ensureModelTargetConnection?: boolean | undefined;
 *   runProfile?: TauriTavernAgentProfileDefinition | null | undefined;
 * }} StartRunInternalOptions
 * @typedef {{
 *   chatRef: TauriTavernChatRef | null | undefined;
 *   stableChatId: string;
 *   generationType?: string | undefined;
 *   options?: AgentRunOptionsInput | undefined;
 * }} RunBridgeDto
 */

/**
 * @param {{ safeInvoke: SafeInvoke; loadScript?: () => Promise<HostChatScript> }} deps
 */
export function createAgentApi({ safeInvoke, loadScript = () => import('../../../script.js') }) {
    const invokeAny = /** @type {(command: string, args?: any) => Promise<any>} */ (safeInvoke);
    const runHandle = createActionHandle(invokeAny, 'agent_run_handle');
    const profiles = createAgentProfilesApi({ safeInvoke });
    const runtime = createAgentRunRuntimeApi({ safeInvoke });
    const subscribeLiveProjection = createAgentRunLiveSubscribe({ safeInvoke });
    /** @type {Map<string, HostCommitBridgeState>} */
    const commitBridges = new Map();

    /** @param {Pick<TauriTavernAgentRunHandle, 'runId' | 'afterSeq'>} run */
    function subscribeRunEvents(run) {
        return createSharedRunEventSubscribe(run.runId, runtime.subscribe, run.afterSeq);
    }

    /**
     * @param {StartPromptSnapshotRunInput} input
     * @returns {Promise<TauriTavernAgentRunHandle>}
     */
    async function startRunWithPromptSnapshot(input) {
        return startRunWithPromptSnapshotInternal(input, { ensureModelTargetConnection: true });
    }

    /**
     * @param {StartPromptSnapshotRunInput} input
     * @param {StartRunInternalOptions} [internalOptions]
     * @returns {Promise<TauriTavernAgentRunHandle>}
     */
    async function startRunWithPromptSnapshotInternal(input, { ensureModelTargetConnection, runProfile = null } = {}) {
        const dto = await normalizePromptSnapshotRunInput(input, {
            safeInvoke,
            ensureModelTargetConnection,
            runProfile,
        });
        const chatLength = (await loadScript()).chat.length;
        /** @type {TauriTavernAgentRunHandle} */
        let handle;
        try {
            handle = await runHandle('start_run', dto);
        } catch (error) {
            const errorMessage = typeof error === 'object' && error !== null && 'message' in error && typeof error.message === 'string'
                ? error.message
                : '';
            // Only a missing inherited version can be replaced by an explicit empty start.
            if (!/^(?:Bad request: |Not found: )?agent\.(?:persist_state_missing|persistent_state_not_found):/u.test(errorMessage)) {
                throw error;
            }
            if (!await confirmEmptyAgentPersist()) {
                throw new DOMException('Agent run cancelled by user', 'AbortError');
            }
            dto.persistBaseStateId = undefined;
            dto.options.startWithEmptyPersist = true;
            handle = await runHandle('start_run', dto);
        }
        attachRunBridges(handle, dto, null, chatLength);
        return handle;
    }

    /**
     * @param {TauriTavernAgentRunHandle} handle
     * @param {RunBridgeDto} dto
     * @param {RestoredHostPresentation | null} [presentation]
     * @param {number | null | undefined} [chatLength]
     */
    function attachRunBridges(handle, dto, presentation = null, chatLength = presentation?.chatLength) {
        const hostSubscribe = subscribeRunEvents(handle);
        const commitBridge = attachHostCommitBridge({
            runId: handle.runId,
            chatRef: dto.chatRef,
            stableChatId: dto.stableChatId,
            generationType: dto.generationType,
            safeInvoke: invokeAny,
            readWorkspaceFile: runtime.readWorkspaceFile,
            readModelTurn: runtime.readModelTurn,
            subscribe: hostSubscribe,
            loadScript,
            presentation,
            chatLength,
            finishPresentation: async finishDto => {
                await runHandle('finish_run_presentation', finishDto);
                commitBridges.delete(handle.runId);
            },
            subscribeLiveProjection: dto.options?.stream !== false
                && dto.options?.presentation === 'foreground'
                ? subscribeLiveProjection
                : null,
        });
        commitBridges.set(handle.runId, commitBridge);
    }

    /**
     * @param {string} runId
     * @returns {Promise<TauriTavernAgentRunCheckpoint>}
     */
    async function readCheckpoint(runId) {
        if (typeof runId !== 'string' || !runId.trim()) throw new Error('runId is required');
        runId = runId.trim();
        const pending = commitBridges.get(runId);
        if (pending?.terminalEvent) await settleHostCommitBridge(pending);
        return runHandle('read_run_checkpoint', { runId });
    }

    /**
     * @param {{
     *   runId?: string | undefined;
     *   checkpoint?: TauriTavernAgentRunCheckpoint | null | undefined;
     *   revisionGuidance?: string | null | undefined;
     * }} [input]
     * @returns {Promise<TauriTavernAgentRunHandle>}
     */
    async function resume({ runId, checkpoint = null, revisionGuidance = null } = {}) {
        const normalizedRunId = String(runId || '').trim();
        const resolvedCheckpoint = checkpoint ?? await readCheckpoint(normalizedRunId);
        if ('sessionId' in resolvedCheckpoint.run && resolvedCheckpoint.run.sessionId) {
            throw new Error('agent.session_resume_unsupported: Session runs cannot be resumed');
        }
        if (resolvedCheckpoint.run.runId !== normalizedRunId) {
            throw new Error('agent.resume_checkpoint_mismatch: checkpoint belongs to another run');
        }
        const revision = revisionGuidance !== null;
        if (resolvedCheckpoint.blockedReason || (!revision && resolvedCheckpoint.nextStep === 'finished')) {
            throw new Error(`agent.resume_unavailable: ${resolvedCheckpoint.blockedReason || 'this run has already finished'}`);
        }
        const presentation = await restoreHostPresentation(normalizedRunId, resolvedCheckpoint.presentation, await loadScript(), revision);
        const chatRef = window.__TAURITAVERN__?.api?.chat?.current?.ref?.();
        const stableChatId = await resolveStableChatId(chatRef);
        /** @type {TauriTavernAgentRunHandle} */
        const handle = await runHandle('resume_run', {
            runId: normalizedRunId,
            expectedTerminalSeq: resolvedCheckpoint.terminalSeq,
            chatRef,
            stableChatId,
            hostPresentation: true,
            ...(revision ? { revision: { guidance: revisionGuidance, previousOutput: presentation.rawCommittedText } } : {}),
        });
        attachRunBridges(handle, {
            chatRef,
            stableChatId,
            generationType: handle.generationType,
            options: { presentation: presentation.liveEnabled ? 'foreground' : 'background' },
        }, presentation);
        return handle;
    }

    /**
     * @param {StartLegacyGenerateRunInput} [input]
     * @returns {Promise<TauriTavernAgentRunHandle>}
     */
    async function startRunFromLegacyGenerate(input = {}) {
        if (!isPlainObject(input)) {
            throw new Error('Agent startRunFromLegacyGenerate input must be an object');
        }

        const generationType = normalizeGenerationType(input.generationType);
        const agentOptions = normalizeAgentRunOptions(input.options, input.presentation);
        const runProfile = await ensureRunProfileModelTargetConnection(input.profileId, safeInvoke);

        return startRunWithPromptSnapshotInternal({
            chatRef: input.chatRef,
            stableChatId: input.stableChatId,
            generationType,
            profileId: input.profileId,
            persistBaseStateId: input.persistBaseStateId,
            generationIntent: mergePlainObject(
                { source: 'chat-native-compile', generationType },
                input.generationIntent,
            ),
            options: agentOptions,
        }, {
            ensureModelTargetConnection: false,
            runProfile,
        });
    }

    /** @param {unknown} input */
    async function copyChatPersistentStates(input) {
        return runHandle('copy_chat_persistent_states', input);
    }

    /** @param {Pick<TauriTavernAgentRunHandle, 'runId'>} handle */
    async function settleChatPresentation({ runId }) {
        const bridge = commitBridges.get(runId);
        if (bridge) await settleHostCommitBridge(bridge);
    }

    return {
        startRunWithPromptSnapshot,
        startRunFromLegacyGenerate,
        readCheckpoint,
        resume,
        cancel: runtime.cancel,
        submitGuidance: runtime.submitGuidance,
        readEvents: runtime.readEvents,
        readWorkspaceFile: runtime.readWorkspaceFile,
        readWorkspaceBytes: runtime.readWorkspaceBytes,
        readTaskDetail: runtime.readTaskDetail,
        readModelTurn: runtime.readModelTurn,
        pruneChatPersistentStates: runtime.pruneChatPersistentStates,
        copyChatPersistentStates,
        retention: runtime.retention,
        subscribe: runtime.subscribe,
        subscribeLiveProjection,
        settleChatPresentation,
        profiles,
        sessions: createAgentSessionsApi({ safeInvoke }),
        tools: createAgentToolsApi({ safeInvoke: invokeAny }),
        listRuns: runtime.listRuns,
    };
}

/**
 * @param {StartPromptSnapshotRunInput} input
 * @param {{
 *   safeInvoke: SafeInvoke;
 *   ensureModelTargetConnection?: boolean | undefined;
 *   runProfile?: TauriTavernAgentProfileDefinition | null | undefined;
 * }} deps
 */
async function normalizePromptSnapshotRunInput(input, { safeInvoke, ensureModelTargetConnection = true, runProfile = null }) {
    if (!input || typeof input !== 'object') {
        throw new Error('Agent startRunWithPromptSnapshot input is required');
    }

    const { chatRef, stableChatId } = await resolveRequiredChatIdentity({
        ...(input.chatRef !== undefined ? { chatRef: input.chatRef } : {}),
        ...(input.stableChatId !== undefined ? { stableChatId: input.stableChatId } : {}),
    });

    const options = normalizeAgentRunOptions(input.options, input.presentation);
    let resolvedRunProfile = runProfile;
    if (ensureModelTargetConnection) {
        resolvedRunProfile = await ensureRunProfileModelTargetConnection(input.profileId ?? input.profile_id, safeInvoke);
    }

    const evaluateEjs = input.evaluateEjs !== undefined
        ? Boolean(input.evaluateEjs)
        : (globalThis.SillyTavern?.getContext?.()?.isPromptTemplateDelegatedToThirdParty?.() ? false : undefined);

    return {
        ...input,
        chatRef,
        stableChatId,
        ...(evaluateEjs !== undefined ? { evaluateEjs } : {}),
        persistBaseStateId: normalizeOptionalString(input.persistBaseStateId),
        options: { ...normalizeAgentRunOptions(
            options,
            options.presentation ?? resolvedRunProfile?.run?.presentation,
        ), hostPresentation: true },
    };
}

/**
 * @param {unknown} profileId
 * @param {SafeInvoke} safeInvoke
 * @returns {Promise<TauriTavernAgentProfileDefinition>}
 */
async function loadRunProfile(profileId, safeInvoke) {
    const resolvedProfileId = normalizeOptionalString(profileId) || DEFAULT_AGENT_PROFILE_ID;
    const result = await createActionHandle(
        /** @type {(command: string, args?: any) => Promise<any>} */ (safeInvoke),
        'agent_profile_handle',
    )('load_profile', {
        profileId: resolvedProfileId,
    });
    const profile = result?.profile;
    if (!profile) {
        throw new Error(`agent.profile_not_found: Agent Profile '${resolvedProfileId}' was not found`);
    }
    return profile;
}

/**
 * @param {unknown} profileId
 * @param {SafeInvoke} safeInvoke
 * @returns {Promise<TauriTavernAgentProfileDefinition>}
 */
async function ensureRunProfileModelTargetConnection(profileId, safeInvoke) {
    const profile = await loadRunProfile(profileId, safeInvoke);
    await ensureModelTargetLlmConnectionForProfile(profile);
    return profile;
}

/**
 * @param {unknown} base
 * @param {unknown} patch
 * @returns {Record<string, unknown>}
 */
function mergePlainObject(base, patch) {
    /** @type {Record<string, unknown>} */
    const output = isPlainObject(base) ? { ...base } : {};
    if (!isPlainObject(patch)) {
        return output;
    }

    for (const [key, value] of Object.entries(patch)) {
        if (isPlainObject(value) && isPlainObject(output[key])) {
            output[key] = mergePlainObject(output[key], value);
        } else {
            output[key] = value;
        }
    }

    return output;
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installAgentApi(api, context) {
    api.agent = createAgentApi(context);
    return api.agent;
}
