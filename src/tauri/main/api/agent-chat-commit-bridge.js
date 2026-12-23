// @ts-check

import { extractErrorText } from '../../../scripts/util/command-error-utils.js';
import {
    TERMINAL_EVENTS,
    createActionHandle,
    normalizeGenerationType,
    reportAsyncError,
    requireRunId,
} from './api-helpers.js';
import { assertCurrentChat } from './agent-chat-identity.js';
import {
    assertActiveAgentMessage,
    captureMessageTarget,
    getActiveMessageId,
    initialCommitSaveType,
    mergeAgentCommitExtraIntoMessage,
    mergePersistentStateExtraIntoMessage,
    normalizeCommitMode,
    persistActiveChat,
    prepareGeneratedReplyForSave,
    restoreAgentExtra,
    snapshotAgentExtra,
} from './agent-chat-message.js';
import {
    commitPreparedReasoning,
    createCommitReasoningState,
    prepareCommitReasoning,
    trackCommitReasoningEvent,
} from './agent-chat-commit-reasoning.js';
import { CHAT_COMMIT_REASON } from '../../../scripts/chat-payload-transport.js';
import { advanceActiveChatRevision } from '../../../scripts/tauri/chat/commit.js';
import { finishHostPresentation } from './agent-chat-presentation-checkpoint.js';
import {
    applyLiveProjectionUpdate,
    createLiveWriteScheduler,
    endLiveWrite,
    finalizeLiveMessage,
    finalizeLivePartial,
    flushLiveWriteFrame,
    stopLiveProjection,
} from './agent-chat-live-write.js';

/**
 * @typedef {import('./agent-chat-commit-reasoning.js').CommitReasoningState} CommitReasoningState
 * @typedef {import('./agent-chat-commit-reasoning.js').ReadModelTurnFn} ReadModelTurnFn
 * @typedef {import('./agent-chat-live-write.js').LiveWriteFileCall} LiveWriteFileCall
 * @typedef {import('./agent-chat-live-write.js').LiveWriteFrame} LiveWriteFrame
 * @typedef {import('./agent-chat-live-write.js').LiveWriteScheduler} LiveWriteScheduler
 * @typedef {import('./agent-chat-message.js').GeneratedReplyPreview} GeneratedReplyPreview
 * @typedef {import('./agent-chat-message.js').HostChatMessage} HostChatMessage
 * @typedef {import('./agent-chat-message.js').HostChatScript} HostChatScript
 * @typedef {import('./agent-chat-message.js').HostWorkspaceFile} HostWorkspaceFile
 * @typedef {import('./agent-chat-presentation-checkpoint.js').FinishHostPresentationFn} FinishHostPresentationFn
 * @typedef {import('./agent-chat-presentation-checkpoint.js').HostPresentationSnapshot} HostPresentationSnapshot
 * @typedef {import('./agent-chat-presentation-checkpoint.js').RestoredHostPresentation} RestoredHostPresentation
 *
 * @typedef {(command: string, args?: unknown) => Promise<unknown>} SafeInvokeFn
 * @typedef {(input: { runId: string; path: string }) => Promise<HostWorkspaceFile>} ReadWorkspaceFileFn
 *
 * @typedef {{
 *   runId: unknown;
 *   chatRef?: TauriTavernChatRef | null | undefined;
 *   stableChatId?: string | null | undefined;
 *   generationType?: unknown;
 *   safeInvoke: SafeInvokeFn;
 *   readWorkspaceFile: ReadWorkspaceFileFn;
 *   readModelTurn?: ReadModelTurnFn | null | undefined;
 *   subscribe: TauriTavernAgentApi['subscribe'];
 *   subscribeLiveProjection?: TauriTavernAgentApi['subscribeLiveProjection'] | null | undefined;
 *   loadScript?: (() => Promise<HostChatScript>) | undefined;
 *   persistChat?: ((script: HostChatScript, commitReason: string) => Promise<void>) | undefined;
 *   scheduleRender?: LiveWriteScheduler | undefined;
 *   presentation?: RestoredHostPresentation | null | undefined;
 *   chatLength?: number | null | undefined;
 *   finishPresentation?: FinishHostPresentationFn | null | undefined;
 * }} HostCommitBridgeOptions
 *
 * @typedef {{
 *   runId: string;
 *   messageId: number | null;
 *   messageRef: HostChatMessage | null;
 *   swipeId: number | null | undefined;
 *   createdMessage: boolean | null;
 *   rawCommittedText: string;
 *   commitSeq: number;
 *   reasoning: CommitReasoningState;
 *   liveWrite: LiveWriteFileCall | null;
 *   liveCall: LiveWriteFileCall | null;
 *   preview: GeneratedReplyPreview | null;
 *   pendingWrite: LiveWriteFileCall | null;
 *   pendingFrame: LiveWriteFrame | null;
 *   liveMessageEventsEmitted: boolean;
 *   settlement: Promise<void> | null;
 *   presentationCheckpoint: HostPresentationSnapshot | null;
 *   chatLength: number | null;
 *   loadScript: () => Promise<HostChatScript>;
 *   persistChat: (script: HostChatScript, commitReason: string) => Promise<void>;
 *   scheduleRender: LiveWriteScheduler;
 *   liveEnabled: boolean;
 *   finishPresentation: FinishHostPresentationFn | null;
 *   terminalEvent: TauriTavernAgentRunEvent | null;
 *   terminal: Promise<void>;
 *   pendingMutation: Promise<void>;
 *   stop: (() => void) | null;
 *   stopLive: (() => void) | null;
 *   chatRef: TauriTavernChatRef | null;
 *   stableChatId: string | null;
 *   generationType: string;
 * }} HostCommitBridgeState
 */

/**
 * @param {HostCommitBridgeOptions} options
 * @returns {HostCommitBridgeState}
 */
export function attachHostCommitBridge({
    runId,
    chatRef = null,
    stableChatId = null,
    generationType = 'normal',
    safeInvoke,
    readWorkspaceFile,
    readModelTurn = null,
    subscribe,
    subscribeLiveProjection = null,
    loadScript = loadMainScript,
    persistChat = persistActiveChat,
    scheduleRender = createLiveWriteScheduler(),
    presentation = null,
    chatLength = null,
    finishPresentation = null,
}) {
    const normalizedRunId = requireRunId(runId);
    /** @type {() => void} */
    let resolveTerminal = () => {};
    /** @type {Promise<void>} */
    const terminal = new Promise(resolve => { resolveTerminal = () => resolve(); });
    /** @type {HostCommitBridgeState} */
    const state = {
        runId: normalizedRunId,
        messageId: null,
        messageRef: null,
        swipeId: null,
        // `createdMessage` tracks whether this run pushed a new chat entry or
        // appended a swipe onto a pre-existing assistant message (regenerate / swipe).
        createdMessage: null,
        // Keep the raw chat target for this run. `append` adds the selected
        // file text as the next raw contribution, then cleanup runs on the
        // whole target so storage-time regex can match across commit chunks.
        rawCommittedText: '',
        commitSeq: 0,
        reasoning: createCommitReasoningState(),
        // The projected write shown in chat. It stays after its projection ends,
        // until a commit or the terminal save takes it over.
        liveWrite: null,
        // The projected call whose appends still extend `liveWrite`.
        liveCall: null,
        // Created on the first render; see createGeneratedReplyPreview.
        preview: null,
        pendingWrite: null,
        pendingFrame: null,
        liveMessageEventsEmitted: false,
        settlement: null,
        presentationCheckpoint: null,
        chatLength,
        loadScript,
        persistChat,
        scheduleRender,
        liveEnabled: typeof subscribeLiveProjection === 'function',
        finishPresentation,
        terminalEvent: null,
        terminal,
        pendingMutation: Promise.resolve(),
        stop: null,
        stopLive: null,
        ...(presentation ?? {}),
        chatRef,
        stableChatId,
        generationType: normalizeGenerationType(generationType),
    };
    const stop = subscribe(normalizedRunId, (event) => {
        trackCommitReasoningEvent(state.reasoning, event);
        if (event?.type === 'output_side_effects_applied') {
            const payload = asPayloadRecord(event?.payload);
            const target = payload.chatRef ?? state.chatRef;
            if (target && typeof target === 'object' && payload.chatRevision != null) {
                advanceActiveChatRevision(target, payload.chatRevision);
            }
            return;
        }
        if (event?.type === 'chat_commit_requested') {
            state.pendingMutation = handleChatCommitRequested({
                state,
                event,
                safeInvoke,
                readWorkspaceFile,
                readModelTurn,
            });
            void state.pendingMutation.catch(reportAsyncError);
            return;
        }

        if (event?.type === 'persistent_state_metadata_update_requested') {
            state.pendingMutation = handlePersistentStateMetadataUpdateRequested({
                state,
                event,
                safeInvoke,
            });
            void state.pendingMutation.catch(reportAsyncError);
            return;
        }

        if (event && TERMINAL_EVENTS.has(event.type)) {
            state.terminalEvent = event;
            resolveTerminal();
            void settleHostCommitBridge(state).catch(reportAsyncError);
        }
    }, { onError: reportAsyncError });

    state.stop = stop;
    if (typeof subscribeLiveProjection === 'function') {
        state.stopLive = subscribeLiveProjection(normalizedRunId, (update) => {
            applyLiveProjectionUpdate(state, update);
        }, { onError: reportAsyncError });
    }
    return state;
}

/**
 * @param {HostCommitBridgeState | null | undefined} state
 * @returns {Promise<void>}
 */
export function settleHostCommitBridge(state) {
    if (!state?.runId) {
        throw new Error('agent.host_commit_bridge_invalid: bridge state is required');
    }
    if (!state.settlement) {
        // Another poller may see the terminal first. Finish only after this
        // bridge has consumed all preceding commit and reasoning events.
        state.settlement = (state.terminalEvent ? Promise.resolve() : state.terminal)
            .then(() => finishHostPresentation(state, finalizeLivePartial, detachHostCommitBridge))
            .catch(/** @param {unknown} error */ error => {
                state.settlement = null;
                throw error;
            });
    }
    return state.settlement;
}

/** @param {HostCommitBridgeState} state */
function detachHostCommitBridge(state) {
    if (typeof state.stop === 'function') {
        state.stop();
    }
    stopLiveProjection(state);
}

/**
 * @param {{
 *   state: HostCommitBridgeState;
 *   event: TauriTavernAgentRunEvent;
 *   safeInvoke: SafeInvokeFn;
 *   readWorkspaceFile: ReadWorkspaceFileFn;
 *   readModelTurn: ReadModelTurnFn | null;
 * }} input
 */
async function handleChatCommitRequested({ state, event, safeInvoke, readWorkspaceFile, readModelTurn }) {
    const payload = asPayloadRecord(event?.payload);
    const commitId = requirePayloadString(payload, 'commitId');

    /** @type {{ messageId: string; error?: undefined } | { error: string; messageId?: undefined }} */
    let resolution;
    let isExplicit = false;
    try {
        await assertCurrentChat(payload.chatRef, optionalPayloadString(payload, 'stableChatId'));
        await flushLiveWriteFrame(state);
        const path = requirePayloadString(payload, 'path');
        const mode = normalizeCommitMode(payload.mode);
        isExplicit = requirePayloadBoolean(payload, 'isExplicit');
        const file = await readWorkspaceFile({ runId: state.runId, path });
        if (file?.sha256 !== requirePayloadString(payload, 'sha256')) {
            throw new Error('agent.chat_commit_workspace_changed: workspace content changed before commit');
        }
        const reasoning = await prepareCommitReasoning(state.reasoning, state.runId, readModelTurn);
        const script = await state.loadScript();
        if (typeof script.saveReply !== 'function') {
            throw new Error('saveReply is not available');
        }
        if (typeof script.cleanUpMessage !== 'function') {
            throw new Error('cleanUpMessage is not available');
        }

        const rawCommitText = String(file?.text ?? '');
        const rawCommittedText = mode === 'append'
            ? state.rawCommittedText + rawCommitText
            : rawCommitText;
        const getMessage = prepareGeneratedReplyForSave(script, rawCommittedText, payload.generationType);

        const isFirstCommit = state.messageId == null;
        /** @type {number} */
        let messageId;
        if (isFirstCommit) {
            const lengthBefore = script.chat.length;
            await script.saveReply({
                type: initialCommitSaveType(payload.generationType, mode),
                getMessage,
                reasoning: reasoning.delta,
            });
            messageId = getActiveMessageId(script.chat);
            captureMessageTarget(state, script.chat, messageId, lengthBefore);
        } else {
            messageId = Number(state.messageId);
            assertActiveAgentMessage(script.chat, state);
            // `getMessage` is the complete cleaned target, not an append
            // fragment. Use appendFinal to rewrite this run's chat message.
            const firstPublishedOutput = state.commitSeq === 0 && state.liveWrite != null;
            await script.saveReply({
                type: 'appendFinal',
                getMessage,
                reasoning: reasoning.delta,
                fromStreaming: firstPublishedOutput,
            });
            if (firstPublishedOutput) {
                await finalizeLiveMessage(state, script, messageId, payload.generationType);
            }
        }

        commitPreparedReasoning(state.reasoning, reasoning);
        state.rawCommittedText = rawCommittedText;
        const message = script.chat[messageId];
        const previousAgentExtra = snapshotAgentExtra(message);
        const nextCommitSeq = state.commitSeq + 1;
        mergeAgentCommitExtraIntoMessage(script.chat, messageId, payload, file, nextCommitSeq);
        try {
            await state.persistChat(script, CHAT_COMMIT_REASON.GENERATION_CHECKPOINT);
        } catch (error) {
            restoreAgentExtra(message, previousAgentExtra);
            throw error;
        }
        state.commitSeq = nextCommitSeq;
        resolution = { messageId: String(messageId) };
    } catch (error) {
        resolution = {
            error: extractErrorText(error),
        };
    }
    if (!resolution.error) {
        endLiveWrite(state);
        state.pendingWrite = null;
        if (isExplicit) {
            stopLiveProjection(state);
        }
    }
    await createActionHandle(safeInvoke, 'agent_run_handle')('resolve_chat_commit', {
        runId: state.runId,
        commitId,
        ...resolution,
    });
}

/**
 * @param {{
 *   state: HostCommitBridgeState;
 *   event: TauriTavernAgentRunEvent;
 *   safeInvoke: SafeInvokeFn;
 * }} input
 */
async function handlePersistentStateMetadataUpdateRequested({ state, event, safeInvoke }) {
    const runHandle = createActionHandle(safeInvoke, 'agent_run_handle');
    const payload = asPayloadRecord(event?.payload);
    const updateId = requirePayloadString(payload, 'updateId');

    try {
        await assertCurrentChat(payload.chatRef, optionalPayloadString(payload, 'stableChatId'));
        const script = await state.loadScript();
        assertActiveAgentMessage(script.chat, state);
        const messageId = Number(state.messageId);
        const stateId = requirePayloadString(payload, 'stateId');
        mergePersistentStateExtraIntoMessage(script.chat, messageId, payload, stateId);
        await state.persistChat(script, CHAT_COMMIT_REASON.MUTATION);

        await runHandle('resolve_persistent_state_metadata_update', {
            runId: state.runId,
            updateId,
        });
    } catch (error) {
        await runHandle('resolve_persistent_state_metadata_update', {
            runId: state.runId,
            updateId,
            error: extractErrorText(error),
        });
    }
}

/** @returns {Promise<HostChatScript>} */
async function loadMainScript() {
    return import('../../../script.js');
}

/**
 * @param {unknown} value
 * @returns {Record<string, unknown>}
 */
function asPayloadRecord(value) {
    return value && typeof value === 'object' && !Array.isArray(value)
        ? /** @type {Record<string, unknown>} */ (value)
        : {};
}

/**
 * @param {Record<string, unknown>} payload
 * @param {string} key
 * @returns {string | null}
 */
function optionalPayloadString(payload, key) {
    const value = payload[key];
    return typeof value === 'string' ? value : null;
}

/**
 * @param {Record<string, unknown>} payload
 * @param {string} key
 * @returns {string}
 */
function requirePayloadString(payload, key) {
    const value = String(payload?.[key] || '').trim();
    if (!value) {
        throw new Error(`agent.host_payload_invalid: ${key} is required`);
    }
    return value;
}

/**
 * @param {Record<string, unknown>} payload
 * @param {string} key
 * @returns {boolean}
 */
function requirePayloadBoolean(payload, key) {
    const value = payload?.[key];
    if (typeof value !== 'boolean') {
        throw new Error(`agent.host_payload_invalid: ${key} must be a boolean`);
    }
    return value;
}
