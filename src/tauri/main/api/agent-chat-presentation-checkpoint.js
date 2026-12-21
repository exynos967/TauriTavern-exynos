// @ts-check

import { assertCurrentChat } from './agent-chat-identity.js';
import { assertActiveAgentMessage } from './agent-chat-message.js';

/**
 * @typedef {import('./agent-chat-commit-reasoning.js').CommitReasoningState} CommitReasoningState
 * @typedef {import('./agent-chat-commit-reasoning.js').SerializedCommitReasoningState} SerializedCommitReasoningState
 * @typedef {import('./agent-chat-live-write.js').LiveWriteFileCall} LiveWriteFileCall
 * @typedef {import('./agent-chat-message.js').HostChatMessage} HostChatMessage
 * @typedef {import('./agent-chat-message.js').HostChatScript} HostChatScript
 *
 * @typedef {{
 *   chatRef: TauriTavernChatRef | null;
 *   stableChatId: string | null;
 *   generationType: string;
 *   liveEnabled: boolean;
 *   chatLength: number;
 *   messageId: number | null;
 *   swipeId: number | null | undefined;
 *   createdMessage: boolean | null;
 *   rawCommittedText: string;
 *   commitSeq: number;
 *   reasoning: SerializedCommitReasoningState;
 *   pendingWrite: LiveWriteFileCall | null;
 *   liveMessageEventsEmitted: boolean;
 * }} HostPresentationSnapshot
 *
 * @typedef {{
 *   chatRef: TauriTavernChatRef | null;
 *   stableChatId: string | null;
 *   generationType: string;
 *   liveEnabled: boolean;
 *   chatLength: number;
 *   messageId: number | null;
 *   messageRef: HostChatMessage | null;
 *   swipeId: number | null | undefined;
 *   createdMessage: boolean | null;
 *   rawCommittedText: string;
 *   commitSeq: number;
 *   reasoning: CommitReasoningState;
 *   pendingWrite: LiveWriteFileCall | null;
 *   liveMessageEventsEmitted: boolean;
 * }} RestoredHostPresentation
 *
 * @typedef {{
 *   runId: string;
 *   terminalSeq: number;
 *   presentation: HostPresentationSnapshot;
 * }} FinishHostPresentationInput
 *
 * @typedef {(input: FinishHostPresentationInput) => Promise<void> | void} FinishHostPresentationFn
 *
 * @typedef {{
 *   chatRef: TauriTavernChatRef | null;
 *   stableChatId: string | null;
 *   generationType: string;
 *   liveEnabled: boolean;
 *   chatLength: number | null;
 *   messageId: number | null;
 *   swipeId: number | null | undefined;
 *   createdMessage: boolean | null;
 *   rawCommittedText: string;
 *   commitSeq: number;
 *   reasoning: CommitReasoningState;
 *   liveMessageEventsEmitted: boolean;
 * }} CapturePresentationState
 *
 * @typedef {CapturePresentationState & {
 *   runId: string;
 *   messageRef: HostChatMessage | null;
 *   liveWrite: LiveWriteFileCall | null;
 *   pendingWrite: LiveWriteFileCall | null;
 *   pendingMutation: Promise<void>;
 *   stopLive: (() => void) | null;
 *   loadScript: () => Promise<HostChatScript>;
 *   presentationCheckpoint: HostPresentationSnapshot | null;
 *   finishPresentation: FinishHostPresentationFn | null;
 *   terminalEvent: TauriTavernAgentRunEvent | null;
 * }} FinishPresentationState
 */

/**
 * @param {CapturePresentationState} state
 * @param {Pick<HostChatScript, 'chat'>} script
 * @param {LiveWriteFileCall | null} pendingWrite
 * @returns {HostPresentationSnapshot}
 */
export function captureHostPresentation(state, script, pendingWrite) {
    return {
        chatRef: state.chatRef,
        stableChatId: state.stableChatId,
        generationType: state.generationType,
        liveEnabled: state.liveEnabled,
        chatLength: state.messageId == null ? state.chatLength ?? script.chat.length : Number(state.messageId) + 1,
        messageId: state.messageId,
        swipeId: state.swipeId,
        createdMessage: state.createdMessage,
        rawCommittedText: state.rawCommittedText,
        commitSeq: state.commitSeq,
        reasoning: {
            commitInvocationIds: [...state.reasoning.commitInvocationIds],
            turns: state.reasoning.turns,
            cursor: state.reasoning.cursor,
        },
        pendingWrite,
        liveMessageEventsEmitted: state.liveMessageEventsEmitted,
    };
}

/**
 * @param {string} runId
 * @param {unknown} presentation
 * @param {Pick<HostChatScript, 'chat'>} script
 * @param {boolean} [revision]
 * @returns {Promise<RestoredHostPresentation>}
 */
export async function restoreHostPresentation(runId, presentation, script, revision = false) {
    if (!presentation || typeof presentation !== 'object') {
        throw new Error('agent.resume_presentation_missing: this run has no saved chat presentation');
    }
    let snapshot = /** @type {HostPresentationSnapshot} */ (presentation);
    await assertCurrentChat(snapshot.chatRef, snapshot.stableChatId);
    if (revision) {
        const message = script.chat.at(-1);
        if (!message || message.extra?.tauritavern?.agent?.runId !== runId) {
            throw new Error('agent.resume_message_changed: the selected message belongs to another run');
        }
        snapshot = {
            ...snapshot,
            chatLength: script.chat.length,
            messageId: script.chat.length - 1,
            swipeId: message.swipe_id,
            rawCommittedText: String(message.mes ?? ''),
        };
    }
    if (script.chat.length !== snapshot.chatLength) {
        throw new Error('agent.resume_chat_changed: the chat has advanced since this run stopped');
    }
    const messageRef = snapshot.messageId == null ? null : (script.chat[snapshot.messageId] ?? null);
    /** @type {RestoredHostPresentation} */
    const restored = {
        ...snapshot,
        messageRef,
        reasoning: {
            ...snapshot.reasoning,
            commitInvocationIds: new Set(snapshot.reasoning.commitInvocationIds),
        },
    };
    if (messageRef) {
        assertActiveAgentMessage(script.chat, restored);
        if (messageRef.extra?.tauritavern?.agent?.runId !== runId) {
            throw new Error('agent.resume_message_changed: the selected message belongs to another run');
        }
    } else if (snapshot.messageId != null) {
        throw new Error('agent.resume_message_missing: this run\'s chat message no longer exists');
    }
    return restored;
}

/**
 * @template {FinishPresentationState} TState
 * @param {TState} state
 * @param {(state: TState) => Promise<void>} finalizePartial
 * @param {(state: TState) => void} detach
 */
export async function finishHostPresentation(state, finalizePartial, detach) {
    if (!state.presentationCheckpoint) {
        state.stopLive?.();
        state.stopLive = null;
        // Commit acknowledgement failures are already reported by the bridge;
        // the runtime owns whether their effects are safe to resume.
        await state.pendingMutation.catch(() => {});
        const script = await state.loadScript();
        const pendingWrite = state.liveWrite ? structuredClone(state.liveWrite) : state.pendingWrite ?? null;
        if (state.messageId != null) {
            const saved = captureHostPresentation(state, script, pendingWrite);
            state.messageRef = (await restoreHostPresentation(state.runId, saved, script)).messageRef;
        }
        await finalizePartial(state);
        state.presentationCheckpoint = captureHostPresentation(state, script, pendingWrite);
    }
    // A failed checkpoint publication retries these same bytes of presentation,
    // without repeating chat writes, regex cleanup or message events.
    if (state.finishPresentation) {
        if (!state.terminalEvent) {
            throw new Error('agent.host_presentation_terminal_missing: terminal event is required');
        }
        await state.finishPresentation({
            runId: state.runId,
            terminalSeq: state.terminalEvent.seq,
            presentation: state.presentationCheckpoint,
        });
    }
    detach(state);
}
