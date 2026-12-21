import { invoke } from '../../../tauri-bridge.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { stripJsonl } from '../../../tauri/main/kernel/chat-utils.js';
import { commitBytes } from '../../../tauri/main/services/files/byte-commit.js';
import { jsonlRecordsToByteChunks, serializeChatPayload } from './jsonl.js';
import { coldSourceForPayload } from './cold-swipes.js';

const INTEGRITY = 'integrity';
const CONFLICT = 'conflict';

/**
 * Per-read-snapshot revision metadata bound to the exact loaded payload array.
 * Side-channel reads (export, search, preview, stale/cancelled loads) never touch
 * `activeChatSession` because they never call `acceptActiveChatRevision`.
 * @type {WeakMap<object, { target: object, targetKey: string, revision: number | undefined }>}
 */
const payloadRevisions = new WeakMap();

/**
 * @typedef {{
 *   readonly sessionToken: number;
 *   readonly targetKey: string;
 *   revision: number | undefined;
 * }} ChatRevisionSessionState
 *
 * @typedef {{
 *   readonly sessionToken: number;
 *   readonly targetKey: string;
 *   readonly getExpectedRevision: () => number | undefined;
 *   readonly advanceRevision: (nextRevision: number | undefined) => void;
 * }} ChatRevisionSessionHandle
 */

/** @type {ChatRevisionSessionState | null} */
let activeChatSession = null;
let nextActiveChatSessionToken = 1;

function isValidRevision(revision) {
    return Number.isSafeInteger(revision) && revision >= 0;
}

function revisionKeyForTarget(target) {
    if (!target || typeof target !== 'object') return null;
    if (target.kind === 'group') {
        return JSON.stringify(['group', stripJsonl(target.chatId)]);
    }
    if (target.kind === 'character') {
        return JSON.stringify(['character', String(target.characterId ?? ''), stripJsonl(target.fileName)]);
    }
    return null;
}

/**
 * Wraps a per-session state object so queued writes from the same session chain
 * revisions together while remaining isolated from later reloads or chat switches.
 * @param {ChatRevisionSessionState} sessionState
 * @returns {ChatRevisionSessionHandle}
 */
function createRevisionSessionHandle(sessionState) {
    return Object.freeze({
        sessionToken: sessionState.sessionToken,
        targetKey: sessionState.targetKey,
        getExpectedRevision: () => sessionState.revision,
        advanceRevision: (nextRevision) => {
            sessionState.revision = isValidRevision(nextRevision) ? nextRevision : undefined;
        },
    });
}

function isRevisionSessionHandle(value) {
    return Boolean(
        value
        && typeof value === 'object'
        && typeof value.sessionToken === 'number'
        && typeof value.targetKey === 'string'
        && typeof value.getExpectedRevision === 'function'
        && typeof value.advanceRevision === 'function',
    );
}

/**
 * Attaches a parsed snapshot's revision strictly to that payload array instance.
 * Must only be called after JSONL parsing succeeds.
 */
export function attachPayloadRevision(payload, target, revision) {
    if (!payload || typeof payload !== 'object') return;
    const targetKey = revisionKeyForTarget(target);
    if (!targetKey) return;
    payloadRevisions.set(payload, {
        target,
        targetKey,
        revision: isValidRevision(revision) ? revision : undefined,
    });
}

export function getPayloadRevision(payload, target = undefined) {
    if (!payload || typeof payload !== 'object') return undefined;
    const entry = payloadRevisions.get(payload);
    if (!entry) return undefined;
    if (target !== undefined) {
        const targetKey = revisionKeyForTarget(target);
        if (!targetKey || entry.targetKey !== targetKey) return undefined;
    }
    return entry.revision;
}

export function discardPayloadRevision(payload) {
    if (payload && typeof payload === 'object') {
        payloadRevisions.delete(payload);
    }
}

/**
 * Binds a loaded snapshot's revision as the current active chat session baseline.
 * Only call once the caller has confirmed this payload is becoming the active chat.
 */
export function acceptActiveChatRevision(target, payload) {
    const entry = payload && typeof payload === 'object' ? payloadRevisions.get(payload) : undefined;
    if (entry) {
        payloadRevisions.delete(payload);
    }

    const targetKey = revisionKeyForTarget(target) ?? entry?.targetKey ?? null;
    if (!targetKey) {
        activeChatSession = null;
        return undefined;
    }

    const revision = entry && entry.targetKey === targetKey && isValidRevision(entry.revision)
        ? entry.revision
        : undefined;

    activeChatSession = {
        targetKey,
        revision,
        sessionToken: nextActiveChatSessionToken++,
    };
    return revision;
}

/**
 * Accepts a payload's pending revision if it has not already been consumed by
 * an explicit `acceptActiveChatRevision` call (used by `acceptColdChatPayload`).
 */
export function acceptPendingPayloadRevision(payload, target = undefined) {
    if (!payload || typeof payload !== 'object') return undefined;
    const entry = payloadRevisions.get(payload);
    if (!entry) return undefined;
    return acceptActiveChatRevision(target ?? entry.target, payload);
}

export function getActiveChatRevision(target) {
    if (!activeChatSession) return undefined;
    const key = revisionKeyForTarget(target);
    if (!key || activeChatSession.targetKey !== key) return undefined;
    return activeChatSession.revision;
}

/**
 * Captures a handle bound to the current active chat session for `target`.
 * Returns `null` if no active session matches `target` at capture time.
 * Callers that enqueue async saves must capture this synchronously at enqueue
 * time so queued writes stay pinned to their originating session's revision chain.
 * @param {object | null | undefined} target
 * @returns {ChatRevisionSessionHandle | null}
 */
export function captureActiveChatRevisionSession(target) {
    if (!activeChatSession) return null;
    const key = revisionKeyForTarget(target);
    if (!key || activeChatSession.targetKey !== key) return null;
    return createRevisionSessionHandle(activeChatSession);
}

/**
 * Returns true if `session` still corresponds to the currently active chat session.
 * @param {ChatRevisionSessionHandle | null | undefined} session
 * @returns {boolean}
 */
export function isActiveChatRevisionSession(session) {
    if (!isRevisionSessionHandle(session) || !activeChatSession) return false;
    return activeChatSession.sessionToken === session.sessionToken
        && activeChatSession.targetKey === session.targetKey;
}

export function clearActiveChatRevision(target = undefined) {
    if (target === undefined) {
        activeChatSession = null;
        return;
    }
    const key = revisionKeyForTarget(target);
    if (key && activeChatSession?.targetKey === key) {
        activeChatSession = null;
    }
}

/**
 * Host commands reject with serde-tagged `CommandError` values: `{ Variant: payload }` plain objects
 * without `message` or `stack`. Every rejection leaves this module as an Error carrying the original
 * value as `cause`; integrity and optimistic-lock conflict failures expose explicit `code` values.
 */
function toChatCommitError(error) {
    if (error instanceof Error) {
        return error;
    }
    if (error?.BadRequest === INTEGRITY) {
        return Object.assign(new Error(INTEGRITY, { cause: error }), { code: INTEGRITY });
    }
    if (typeof error?.Conflict === 'string') {
        return Object.assign(new Error(extractErrorText(error), { cause: error }), { code: CONFLICT, status: 409 });
    }
    return new Error(extractErrorText(error), { cause: error });
}

function invokeChatCommit(...args) {
    return invoke(...args).catch((error) => {
        throw toChatCommitError(error);
    });
}

export async function commitChatMetadata({
    target,
    chatMetadata,
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    return commitChatRecords({
        target,
        operation: { kind: 'metadata' },
        records: [serializeJson(chatMetadata)],
        commitReason: 'mutation',
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

export async function commitChatMetadataExtension({
    target,
    namespace,
    value,
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    return commitChatRecords({
        target,
        operation: { kind: 'metadataExtension', namespace },
        records: [serializeJson(value)],
        commitReason: 'mutation',
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

function serializeJson(value) {
    const text = JSON.stringify(value);
    if (text === undefined) throw new Error('Chat commit value must serialize to JSON');
    return text;
}

export async function commitChatPayload({
    target,
    payload,
    force,
    commitReason,
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    const records = serializeChatPayload(payload);
    const coldSourceId = coldSourceForPayload(payload);
    return commitChatRecords({
        target,
        operation: { kind: 'payload', force, ...(coldSourceId === undefined ? {} : { coldSourceId }) },
        records,
        commitReason,
        expectedRevision,
        force: Boolean(force),
        payload,
        useActiveSessionRevision,
        revisionSession,
    });
}

// Callers capture all payload values as JSON text before this first await.
async function commitChatRecords({
    target,
    operation,
    records,
    commitReason,
    expectedRevision = undefined,
    force = false,
    payload = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    const targetKey = revisionKeyForTarget(target);
    const payloadEntry = payload && typeof payload === 'object' ? payloadRevisions.get(payload) : undefined;
    const hasMatchingPayloadRevision = Boolean(
        payloadEntry && targetKey && payloadEntry.targetKey === targetKey && isValidRevision(payloadEntry.revision),
    );
    const hasExplicitRevisionSession = revisionSession !== undefined;
    const hasMatchingRevisionSession = Boolean(
        !hasMatchingPayloadRevision
        && isRevisionSessionHandle(revisionSession)
        && targetKey
        && revisionSession.targetKey === targetKey,
    );
    const boundActiveSession = !hasExplicitRevisionSession
        && useActiveSessionRevision
        && !hasMatchingPayloadRevision
        && activeChatSession
        && targetKey
        && activeChatSession.targetKey === targetKey
        ? activeChatSession
        : null;

    let resolvedExpectedRevision;
    if (isValidRevision(expectedRevision)) {
        resolvedExpectedRevision = expectedRevision;
    } else if (force) {
        resolvedExpectedRevision = undefined;
    } else if (hasMatchingPayloadRevision) {
        resolvedExpectedRevision = payloadEntry.revision;
    } else if (hasMatchingRevisionSession) {
        resolvedExpectedRevision = revisionSession.getExpectedRevision();
    } else if (boundActiveSession) {
        resolvedExpectedRevision = boundActiveSession.revision;
    }

    const beginArgs = resolvedExpectedRevision === undefined
        ? { target, operation }
        : { target, operation, expectedRevision: resolvedExpectedRevision };
    const result = await commitBytes({
        begin: () => invokeChatCommit('begin_chat_commit', beginArgs),
        frames: maxChunkBytes => jsonlRecordsToByteChunks(records, { maxChunkBytes }),
        append: (body, options) => invokeChatCommit('append_chat_commit_chunk', body, options),
        finish: (sessionId, expectedSize) => invokeChatCommit('finish_chat_commit', {
            sessionId,
            expectedSize,
            commitReason,
        }),
        abort: sessionId => invokeChatCommit('abort_chat_commit', { sessionId }),
    });

    const nextRevision = isValidRevision(result?.revision) ? result.revision : undefined;
    if (hasMatchingRevisionSession) {
        revisionSession.advanceRevision(nextRevision);
    } else if (boundActiveSession) {
        boundActiveSession.revision = nextRevision;
    } else if (hasMatchingPayloadRevision && payload && typeof payload === 'object') {
        payloadRevisions.set(payload, {
            target: payloadEntry.target,
            targetKey,
            revision: nextRevision,
        });
    }

    return result;
}
