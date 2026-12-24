// @ts-check

import { createStreamingRenderScheduler } from '../../../scripts/tauri/perf/streaming-render-policy.js';
import { mustGetSillyTavernContext } from '../adapters/st/active-chat-ref.js';
import { assertCurrentChat } from './agent-chat-identity.js';
import {
    assertActiveAgentMessage,
    captureMessageTarget,
    createGeneratedReplyPreview,
    finalizeGeneratedMessage,
    getActiveMessageId,
    initialCommitSaveType,
    isAutoCommitTextPath,
} from './agent-chat-message.js';
import { CHAT_COMMIT_REASON } from '../../../scripts/chat-payload-transport.js';
import { reportAsyncError } from './api-helpers.js';

// The chat preview of a foreground run's live write_file content, on the commit bridge state.

/**
 * @typedef {import('./agent-chat-message.js').GeneratedReplyPreview} GeneratedReplyPreview
 * @typedef {import('./agent-chat-message.js').HostChatMessage} HostChatMessage
 * @typedef {import('./agent-chat-message.js').HostChatScript} HostChatScript
 *
 * @typedef {Extract<TauriTavernAgentRunLiveToolCall, { toolId: 'builtin:workspace.write_file' }>} LiveWriteFileCall
 * @typedef {{ cancel: (() => void) | null; promise: Promise<void> | null }} LiveWriteFrame
 * @typedef {(render: () => unknown) => () => void} LiveWriteScheduler
 * @typedef {{ invocationId: string; toolCallIndex: number }} LiveCallIdentity
 *
 * @typedef {{
 *   runId: string;
 *   chatRef: TauriTavernChatRef | null;
 *   stableChatId: string | null;
 *   generationType: string;
 *   messageId: number | null;
 *   messageRef: HostChatMessage | null;
 *   swipeId: number | null | undefined;
 *   createdMessage: boolean | null;
 *   commitSeq: number;
 *   liveWrite: LiveWriteFileCall | null;
 *   liveCall: LiveWriteFileCall | null;
 *   preview: GeneratedReplyPreview | null;
 *   pendingFrame: LiveWriteFrame | null;
 *   liveMessageEventsEmitted: boolean;
 *   liveEnabled: boolean;
 *   stopLive: (() => void) | null;
 *   loadScript: () => Promise<HostChatScript>;
 *   persistChat: (script: HostChatScript, commitReason: string) => Promise<void>;
 *   scheduleRender: LiveWriteScheduler;
 * }} LiveWriteBridgeState
 */

/**
 * Paces one run's preview renders by the user's streaming FPS.
 * @returns {LiveWriteScheduler}
 */
export function createLiveWriteScheduler() {
    /** @type {{ streaming_fps?: unknown } | null} */
    let powerUserSettings = null;
    return createStreamingRenderScheduler(() => {
        powerUserSettings ??= mustGetSillyTavernContext().powerUserSettings;
        return powerUserSettings?.streaming_fps;
    });
}

/**
 * @param {LiveWriteBridgeState} state
 * @param {TauriTavernAgentRunLiveUpdate} update
 */
export function applyLiveProjectionUpdate(state, update) {
    switch (update.type) {
        case 'snapshot': {
            state.liveCall = null;
            for (const call of update.calls) {
                acceptLiveCall(state, call);
            }
            scheduleLiveWriteFrame(state);
            return;
        }
        case 'replace': {
            if (acceptLiveCall(state, update.call)) {
                scheduleLiveWriteFrame(state);
            }
            return;
        }
        case 'append': {
            const call = state.liveCall;
            if (!call || !sameLiveCall(call, update)) return;
            if (update.field === 'path') {
                call.path += update.text;
            } else if (update.field === 'content') {
                call.content += update.text;
            } else {
                throw new Error(`agent.live_write_field_invalid: unsupported write field ${update.field}`);
            }
            scheduleLiveWriteFrame(state);
            return;
        }
        case 'remove':
            // Removal ends the call, not the content the user has already received.
            if (sameLiveCall(state.liveCall, update)) {
                state.liveCall = null;
            }
            return;
        case 'responseReplace':
        case 'responseAppend':
        case 'responseRemove':
            return;
        default:
            throw new Error(`agent.live_update_invalid: unsupported update ${/** @type {{ type?: unknown }} */ (update).type}`);
    }
}

/**
 * @param {LiveWriteBridgeState} state
 * @param {TauriTavernAgentRunLiveToolCall} call
 * @returns {boolean} Whether the call is a write the chat now shows
 */
function acceptLiveCall(state, call) {
    if (call.toolId === 'builtin:workspace.write_file'
        && call.invocationExitPolicy === 'run_finish_allowed') {
        state.liveWrite = call;
        state.liveCall = call;
        return true;
    }
    if (sameLiveCall(state.liveCall, call)) {
        state.liveCall = null;
    }
    return false;
}

/** @param {Pick<LiveWriteBridgeState, 'liveWrite' | 'liveCall'>} state */
export function endLiveWrite(state) {
    state.liveWrite = null;
    state.liveCall = null;
}

/**
 * @param {LiveWriteFileCall | null} call
 * @param {LiveCallIdentity} update
 * @returns {boolean}
 */
function sameLiveCall(call, update) {
    return call?.invocationId === update.invocationId
        && call?.toolCallIndex === update.toolCallIndex;
}

/** @param {LiveWriteBridgeState} state */
function scheduleLiveWriteFrame(state) {
    if (state.pendingFrame || !state.liveWrite) return;
    /** `cancel` is set until the render starts. @type {LiveWriteFrame} */
    const frame = { cancel: null, promise: null };
    state.pendingFrame = frame;
    frame.cancel = state.scheduleRender(() => {
        frame.cancel = null;
        frame.promise = renderCurrentLiveWrite(state).finally(() => {
            if (state.pendingFrame === frame) {
                state.pendingFrame = null;
            }
        });
        void frame.promise.catch(reportAsyncError);
        return frame.promise;
    });
}

/**
 * Cancels the frame if its render has not started.
 * @param {Pick<LiveWriteBridgeState, 'pendingFrame'>} state
 * @returns {Promise<void> | null} The render in progress, if any.
 */
function cancelPendingLiveWriteFrame(state) {
    const frame = state.pendingFrame;
    if (!frame) return null;
    if (!frame.cancel) return frame.promise;
    frame.cancel();
    state.pendingFrame = null;
    return null;
}

/** @param {LiveWriteBridgeState} state */
export async function flushLiveWriteFrame(state) {
    await cancelPendingLiveWriteFrame(state);
    await renderCurrentLiveWrite(state);
}

/** @param {LiveWriteBridgeState} state */
async function renderCurrentLiveWrite(state) {
    const current = state.liveWrite;
    if (!current
        || !isAutoCommitTextPath(current.path)) {
        return;
    }

    const script = await state.loadScript();
    await assertCurrentChat(state.chatRef, state.stableChatId);
    state.preview ??= createGeneratedReplyPreview(script, state.generationType);

    if (state.messageId == null) {
        const getMessage = state.preview.text(current.content);
        if (!getMessage) return;
        const lengthBefore = script.chat.length;
        await script.saveReply({
            type: initialCommitSaveType(state.generationType, 'replace'),
            getMessage,
            fromStreaming: true,
        });
        const messageId = getActiveMessageId(script.chat);
        captureMessageTarget(state, script.chat, messageId, lengthBefore);
    }

    const latest = state.liveWrite;
    if (!latest
        || !isAutoCommitTextPath(latest.path)) {
        return;
    }
    const text = state.preview.text(latest.content);
    if (!text) return;

    const message = assertActiveAgentMessage(script.chat, state);
    const messageId = Number(state.messageId);
    if (message.mes !== text) {
        message.mes = text;
        if (typeof script.syncMesToSwipe !== 'function' || !script.syncMesToSwipe(messageId)) {
            throw new Error('agent.live_write_swipe_sync_failed: active swipe could not be updated');
        }
    }
    state.preview.write(messageId, text);
}

/** @param {LiveWriteBridgeState} state */
export async function finalizeLivePartial(state) {
    if (!state.liveWrite) return;
    await flushLiveWriteFrame(state);
    if (state.messageId == null) return;

    await assertCurrentChat(state.chatRef, state.stableChatId);
    const script = await state.loadScript();
    const message = assertActiveAgentMessage(script.chat, state);
    const messageId = Number(state.messageId);
    const firstPublishedOutput = state.commitSeq === 0;
    await script.saveReply({
        type: 'appendFinal',
        getMessage: String(message.mes ?? ''),
        fromStreaming: firstPublishedOutput,
    });
    if (firstPublishedOutput) {
        await finalizeLiveMessage(state, script, messageId, state.generationType);
    }
    await state.persistChat(script, CHAT_COMMIT_REASON.GENERATION_CHECKPOINT);
    endLiveWrite(state);
}

/**
 * @param {Pick<LiveWriteBridgeState, 'liveMessageEventsEmitted'>} state
 * @param {Pick<HostChatScript, 'eventSource' | 'event_types' | 'finalizeMessageContent'>} script
 * @param {number} messageId
 * @param {unknown} generationType
 */
export async function finalizeLiveMessage(state, script, messageId, generationType) {
    if (state.liveMessageEventsEmitted) return script.finalizeMessageContent(messageId);
    await finalizeGeneratedMessage(script, messageId, generationType);
    state.liveMessageEventsEmitted = true;
}

/** @param {Pick<LiveWriteBridgeState, 'liveEnabled' | 'stopLive' | 'pendingFrame' | 'liveWrite' | 'liveCall'>} state */
export function stopLiveProjection(state) {
    state.liveEnabled = false;
    if (typeof state.stopLive === 'function') {
        state.stopLive();
        state.stopLive = null;
    }
    cancelPendingLiveWriteFrame(state);
    endLiveWrite(state);
}
