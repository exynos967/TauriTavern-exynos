// @ts-check

const AUTO_COMMIT_TEXT_EXTENSIONS = new Set(['md', 'markdown', 'txt', 'text']);

/**
 * @typedef {'replace' | 'append'} ChatCommitMode
 *
 * @typedef {{
 *   seq: number;
 *   commitId: unknown;
 *   path: string;
 *   mode: ChatCommitMode;
 *   reason: string | undefined;
 *   chars: number;
 *   words: number;
 *   sha256: string;
 * }} AgentMessageCommitRecord
 *
 * @typedef {{
 *   path: string;
 *   target: 'message_body';
 *   chars: number;
 *   words: number;
 *   sha256: string;
 * }} AgentMessageArtifactRecord
 *
 * @typedef {{
 *   version?: number;
 *   runId?: unknown;
 *   workspaceId?: unknown;
 *   stableChatId?: unknown;
 *   profileId?: unknown;
 *   persistStateId?: string;
 *   persistBaseStateId?: unknown;
 *   persistStateStatus?: string;
 *   persistChangeCount?: number;
 *   commitId?: unknown;
 *   commitSeq?: number;
 *   commits?: AgentMessageCommitRecord[];
 *   artifacts?: AgentMessageArtifactRecord[];
 *   [key: string]: unknown;
 * }} AgentMessageExtra
 *
 * @typedef {{
 *   agent?: AgentMessageExtra;
 *   stateId?: string;
 *   messageVars?: Record<string, unknown>;
 *   [key: string]: unknown;
 * }} TauriTavernMessageExtra
 *
 * @typedef {{
 *   extra?: Record<string, unknown> | undefined;
 * }} ChatMessageSwipeInfo
 *
 * @typedef {{
 *   tauritavern?: TauriTavernMessageExtra;
 *   reasoning?: string;
 *   [key: string]: unknown;
 * }} HostChatMessageExtra
 *
 * @typedef {{
 *   mes?: string;
 *   swipe_id?: number;
 *   swipes?: Array<string | null>;
 *   swipe_info?: Array<ChatMessageSwipeInfo | null | undefined>;
 *   variables?: Array<Record<string, unknown> | undefined>;
 *   extra?: HostChatMessageExtra;
 * }} HostChatMessage
 *
 * @typedef {{
 *   text: (rawText: string) => string;
 *   write: (messageId: number, text: string) => void;
 * }} GeneratedReplyPreview
 *
 * @typedef {{
 *   messageId: number | null;
 *   messageRef: HostChatMessage | null | undefined;
 *   swipeId: number | null | undefined;
 * }} HostMessageTargetState
 *
 * @typedef {{
 *   runId: string;
 *   messageId: number | null;
 *   messageRef: HostChatMessage | null;
 *   swipeId: number | null | undefined;
 *   createdMessage: boolean | null;
 * }} CaptureMessageTargetState
 *
 * @typedef {{
 *   path: string;
 *   text?: string;
 *   chars: unknown;
 *   words: unknown;
 *   sha256: string;
 * }} HostWorkspaceFile
 *
 * @typedef {{
 *   chat: HostChatMessage[];
 *   cleanUpMessage: (options: {
 *     getMessage: string;
 *     isImpersonate: boolean;
 *     isContinue: boolean;
 *     displayIncompleteSentences?: boolean;
 *     stoppingStrings?: string[] | null;
 *   }) => string;
 *   getStoppingStrings: (isImpersonate: boolean, isContinue: boolean) => string[];
 *   createStreamingMesTextWriter: () => (messageId: number, text: string) => void;
 *   balanceStreamingMarkup: (text: string) => string;
 *   saveReply: (options: {
 *     type: string;
 *     getMessage: string;
 *     reasoning?: string;
 *     fromStreaming?: boolean;
 *   }) => Promise<unknown>;
 *   syncMesToSwipe?: (messageId?: number | null) => boolean;
 *   finalizeMessageContent: (messageId: number, event?: string | null, ...args: unknown[]) => Promise<unknown>;
 *   eventSource?: { emit?: (event: string, ...args: unknown[]) => unknown };
 *   event_types?: {
 *     MESSAGE_RECEIVED: string;
 *     CHARACTER_MESSAGE_RENDERED: string;
 *     [key: string]: string;
 *   };
 *   saveChat?: (options?: { commitReason?: string }) => Promise<unknown>;
 * }} HostChatScript
 */

/**
 * @param {Pick<HostChatScript, 'cleanUpMessage'>} script
 * @param {string} rawText
 * @param {unknown} generationType
 * @returns {string}
 */
export function prepareGeneratedReplyForSave(script, rawText, generationType) {
    // saveReply is a low-level chat writer. Legacy generation runs cleanup
    // before saveReply, so Agent commit must preserve that boundary here.
    const type = String(generationType || 'normal').trim() || 'normal';
    return script.cleanUpMessage({
        getMessage: rawText,
        isImpersonate: type === 'impersonate',
        isContinue: type === 'continue',
        displayIncompleteSentences: false,
    });
}

/**
 * The chat preview of one run's live write. `text` applies the streaming reply cleanup with the stopping strings
 * of the run's first render; `write` shows a text through the streaming preview writer, with open markup balanced.
 * @param {Pick<HostChatScript, 'cleanUpMessage' | 'getStoppingStrings' | 'createStreamingMesTextWriter' | 'balanceStreamingMarkup'>} script
 * @param {unknown} generationType
 * @returns {GeneratedReplyPreview}
 */
export function createGeneratedReplyPreview(script, generationType) {
    const type = String(generationType || 'normal').trim() || 'normal';
    const isImpersonate = type === 'impersonate';
    const isContinue = type === 'continue';
    const stoppingStrings = script.getStoppingStrings(isImpersonate, isContinue);
    const writeMesText = script.createStreamingMesTextWriter();
    return {
        /** @param {string} rawText @returns {string} */
        text: rawText => script.cleanUpMessage({
            getMessage: rawText,
            isImpersonate,
            isContinue,
            displayIncompleteSentences: true,
            stoppingStrings,
        }),
        /** @param {number} messageId @param {string} text */
        write: (messageId, text) => writeMesText(messageId, script.balanceStreamingMarkup(text)),
    };
}

/**
 * @param {unknown} value
 * @returns {ChatCommitMode}
 */
export function normalizeCommitMode(value) {
    const mode = String(value || 'replace').trim();
    if (mode !== 'replace' && mode !== 'append') {
        throw new Error('agent.chat_commit_mode_invalid: mode must be replace or append');
    }
    return mode;
}

/**
 * @param {unknown} generationType
 * @param {ChatCommitMode} mode
 * @returns {string}
 */
export function initialCommitSaveType(generationType, mode) {
    const type = String(generationType || 'normal').trim() || 'normal';
    if (mode === 'append' || type === 'append' || type === 'continue' || type === 'appendFinal') {
        return 'normal';
    }
    return type;
}

/**
 * @param {unknown} path
 * @returns {boolean}
 */
export function isAutoCommitTextPath(path) {
    const name = String(path || '').split('/').at(-1) || '';
    const dot = name.lastIndexOf('.');
    return dot > 0 && AUTO_COMMIT_TEXT_EXTENSIONS.has(name.slice(dot + 1).toLowerCase());
}

/**
 * @param {HostChatMessage[]} chat
 * @returns {number}
 */
export function getActiveMessageId(chat) {
    if (!Array.isArray(chat) || chat.length === 0) {
        throw new Error('agent.chat_commit_message_missing: saveReply did not create a chat message');
    }
    return chat.length - 1;
}

/**
 * @param {CaptureMessageTargetState} state
 * @param {HostChatMessage[]} chat
 * @param {number} messageId
 * @param {number} lengthBefore
 */
export function captureMessageTarget(state, chat, messageId, lengthBefore) {
    const message = chat[messageId];
    const swipeId = readMessageSwipeId(message);
    if (!message || typeof message !== 'object' || swipeId == null) {
        throw new Error('agent.chat_commit_message_invalid: active chat message is invalid');
    }

    state.messageId = messageId;
    state.messageRef = message;
    state.swipeId = swipeId;
    // saveReply for type='swipe' / 'regenerate' against an existing
    // assistant message appends a new swipe in-place instead of pushing a new entry.
    state.createdMessage = chat.length > lengthBefore;
    if (!state.createdMessage) {
        restoreAgentExtra(message, null);
    }
    mergeAgentExtra(message, { runId: state.runId });
}

/**
 * @param {HostChatMessage[]} chat
 * @param {HostMessageTargetState} state
 * @returns {HostChatMessage}
 */
export function assertActiveAgentMessage(chat, state) {
    const messageId = Number(state.messageId);
    if (!Array.isArray(chat) || chat.length - 1 !== messageId) {
        throw new Error('agent.chat_commit_message_mismatch: this run can only update its active chat message');
    }
    const message = chat[messageId];
    if (!message
        || message !== state.messageRef
        || readMessageSwipeId(message) !== state.swipeId) {
        throw new Error('agent.chat_commit_message_mismatch: active chat message changed during this run');
    }
    return message;
}

/**
 * @param {Pick<HostChatScript, 'eventSource' | 'event_types' | 'finalizeMessageContent'>} script
 * @param {number} messageId
 * @param {unknown} generationType
 */
export async function finalizeGeneratedMessage(script, messageId, generationType) {
    if (typeof script.eventSource?.emit !== 'function' || !script.event_types) {
        throw new Error('agent.message_events_unavailable: SillyTavern message events are unavailable');
    }
    const type = String(generationType || 'normal').trim() || 'normal';
    await script.eventSource.emit(script.event_types.MESSAGE_RECEIVED, messageId, type);
    await script.finalizeMessageContent(messageId, script.event_types.CHARACTER_MESSAGE_RENDERED, type);
}

/**
 * @param {HostChatMessage[]} chat
 * @param {number} messageId
 * @param {Record<string, unknown>} payload
 * @param {HostWorkspaceFile} file
 * @param {number} commitSeq
 */
export function mergeAgentCommitExtraIntoMessage(chat, messageId, payload, file, commitSeq) {
    if (!Array.isArray(chat) || chat.length <= messageId) {
        throw new Error('agent.chat_commit_message_missing: active chat message is missing');
    }

    const message = chat[messageId];
    if (!message || typeof message !== 'object') {
        throw new Error('agent.chat_commit_message_invalid: active chat message is invalid');
    }

    const previousAgent = message.extra?.tauritavern?.agent;
    const previousCommits = Array.isArray(previousAgent?.commits) ? previousAgent.commits : [];
    const chars = requireNonNegativeInteger(file?.chars, 'chars');
    const words = requireNonNegativeInteger(file?.words, 'words');
    /** @type {AgentMessageCommitRecord} */
    const commit = {
        seq: commitSeq,
        commitId: payload.commitId,
        path: file.path,
        mode: normalizeCommitMode(payload.mode),
        reason: typeof payload.reason === 'string' ? payload.reason : undefined,
        chars,
        words,
        sha256: file.sha256,
    };
    mergeAgentExtra(message, {
        version: 2,
        runId: payload.runId,
        workspaceId: payload.workspaceId,
        stableChatId: payload.stableChatId,
        profileId: payload.profileId ?? null,
        persistBaseStateId: payload.persistBaseStateId ?? null,
        persistStateStatus: 'not_committed',
        commitId: payload.commitId,
        commitSeq,
        commits: [...previousCommits, commit],
        artifacts: [{
            path: file.path,
            target: 'message_body',
            chars,
            words,
            sha256: file.sha256,
        }],
    });
}

/**
 * @param {HostChatMessage[]} chat
 * @param {number} messageId
 * @param {Record<string, unknown>} payload
 * @param {string} stateId
 */
export function mergePersistentStateExtraIntoMessage(chat, messageId, payload, stateId) {
    if (!Array.isArray(chat) || chat.length <= messageId) {
        throw new Error('agent.persistent_state_message_missing: target chat message is missing');
    }

    const message = chat[messageId];
    if (!message || typeof message !== 'object') {
        throw new Error('agent.persistent_state_message_invalid: target chat message is invalid');
    }
    if (message.extra?.tauritavern?.agent?.runId !== payload.runId) {
        throw new Error('agent.persistent_state_message_mismatch: target message belongs to another run');
    }

    message.extra ??= {};
    message.extra.tauritavern ??= {};
    message.extra.tauritavern.stateId = stateId;
    if (payload.messageVars && typeof payload.messageVars === 'object' && !Array.isArray(payload.messageVars)) {
        const messageVars = /** @type {Record<string, unknown>} */ (payload.messageVars);
        message.extra.tauritavern.messageVars = structuredClone(messageVars);
        const swipeId = Number(message.swipe_id ?? 0);
        if (!Array.isArray(message.variables)) message.variables = [];
        message.variables[swipeId] = structuredClone(messageVars);
    }
    mergeAgentExtra(message, {
        persistStateId: stateId,
        persistBaseStateId: payload.baseStateId ?? null,
        persistStateStatus: 'committed',
        persistChangeCount: Number(payload.changeCount ?? 0),
    });
}

/**
 * @param {HostChatMessage | null | undefined} message
 * @returns {AgentMessageExtra | null}
 */
export function snapshotAgentExtra(message) {
    return structuredClone(message?.extra?.tauritavern?.agent ?? null);
}

/**
 * @param {HostChatMessage | null | undefined} message
 * @param {AgentMessageExtra | null} snapshot
 */
export function restoreAgentExtra(message, snapshot) {
    if (!message || typeof message !== 'object') {
        throw new Error('agent.chat_commit_message_invalid: active chat message is invalid');
    }
    if (snapshot === null) {
        const extra = message.extra;
        const tauritavern = extra?.tauritavern;
        if (extra && tauritavern && typeof tauritavern === 'object') {
            delete tauritavern.agent;
            if (Object.keys(tauritavern).length === 0) delete extra.tauritavern;
        }
    } else {
        message.extra ??= {};
        message.extra.tauritavern = {
            ...(message.extra.tauritavern || {}),
            agent: structuredClone(snapshot),
        };
    }
    syncActiveSwipeExtra(message);
}

/**
 * @param {Pick<HostChatScript, 'saveChat'>} script
 * @param {string} commitReason
 * @returns {Promise<void>}
 */
export async function persistActiveChat(script, commitReason) {
    const groupChats = await import('../../../scripts/group-chats.js');
    const selectedGroup = groupChats.selected_group;
    if (selectedGroup) {
        if (typeof groupChats.saveGroupChat !== 'function') {
            throw new Error('saveGroupChat is not available');
        }
        await groupChats.saveGroupChat(selectedGroup, true, false, commitReason);
        return;
    }

    if (typeof script.saveChat !== 'function') {
        throw new Error('saveChat is not available');
    }
    await script.saveChat({ commitReason });
}

/**
 * @param {HostChatMessage | null | undefined} message
 * @returns {number | null}
 */
function readMessageSwipeId(message) {
    const swipeId = Number(message?.swipe_id);
    return Number.isInteger(swipeId) && swipeId >= 0 ? swipeId : null;
}

/**
 * @param {HostChatMessage} message
 */
function syncActiveSwipeExtra(message) {
    const swipeId = Number(message.swipe_id);
    const swipeInfo = Array.isArray(message.swipe_info) && Number.isInteger(swipeId)
        ? message.swipe_info[swipeId]
        : null;
    if (swipeInfo) {
        swipeInfo.extra = structuredClone(message.extra);
    }
}

/**
 * @param {HostChatMessage} message
 * @param {AgentMessageExtra} patch
 */
function mergeAgentExtra(message, patch) {
    message.extra ??= {};
    message.extra.tauritavern = {
        ...message.extra.tauritavern,
        agent: {
            ...message.extra.tauritavern?.agent,
            ...patch,
        },
    };
    syncActiveSwipeExtra(message);
}

/**
 * @param {unknown} value
 * @param {string} key
 * @returns {number}
 */
function requireNonNegativeInteger(value, key) {
    const number = Number(value);
    if (!Number.isInteger(number) || number < 0) {
        throw new Error(`agent.host_workspace_file_invalid: ${key} must be a non-negative integer`);
    }
    return number;
}
