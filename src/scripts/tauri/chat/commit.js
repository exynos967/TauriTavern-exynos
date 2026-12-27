import { invoke } from '../../../tauri-bridge.js';
import { extractErrorText } from '../../util/command-error-utils.js';
import { stripJsonl } from '../../../tauri/main/kernel/chat-utils.js';
import { commitChunkedDomain } from '../../../tauri/main/services/files/byte-commit.js';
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
const pendingEditorReads = new Set();
const pendingChatWrites = new Set();
const pendingPluginWrites = new Map();

/**
 * @typedef {{
 *   readonly sessionToken: number;
 *   readonly targetKey: string;
 *   revision: number | undefined;
 *   externalRevision?: number;
 *   matchesRecords: (records: string[]) => boolean;
 *   readonly supersededBySync: boolean;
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

function normalizeRevisionCharacterId(value) {
    return String(value ?? '').trim().replace(/\.png$/i, '');
}

function normalizeRevisionStem(value) {
    return stripJsonl(String(value ?? '').trim());
}

function revisionKeyForTarget(target) {
    if (!target || typeof target !== 'object') return null;
    if (target.kind === 'group') {
        const chatId = normalizeRevisionStem(target.chatId);
        return chatId ? JSON.stringify(['group', chatId]) : null;
    }
    if (target.kind === 'character') {
        const characterId = normalizeRevisionCharacterId(target.characterId);
        const fileName = normalizeRevisionStem(target.fileName);
        return characterId && fileName ? JSON.stringify(['character', characterId, fileName]) : null;
    }
    return null;
}

/**
 * Returns true when `a` and `b` identify the same canonical chat revision target.
 * @param {object | null | undefined} a
 * @param {object | null | undefined} b
 * @returns {boolean}
 */
export function isSameRevisionTarget(a, b) {
    const keyA = revisionKeyForTarget(a);
    const keyB = revisionKeyForTarget(b);
    return Boolean(keyA && keyB && keyA === keyB);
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
            if (sessionState.supersededBySync) return;
            const validNext = isValidRevision(nextRevision) ? nextRevision : undefined;
            sessionState.revision = validNext;
            // If an explicit overwrite recovery succeeded on a handle detached by
            // `advanceActiveChatRevision`, advance the active baseline without
            // mutating any intermediate queued handle's closed-over state object.
            if (
                validNext !== undefined
                && activeChatSession
                && activeChatSession !== sessionState
                && activeChatSession.sessionToken === sessionState.sessionToken
                && activeChatSession.targetKey === sessionState.targetKey
                && (activeChatSession.revision === undefined || validNext > activeChatSession.revision)
            ) {
                activeChatSession = {
                    ...activeChatSession,
                    revision: validNext,
                };
            }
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

// Only an in-flight editor read needs to know about overlapping writes. Never
// attach a newer revision to older bytes: that would defeat the save-time CAS.
export function watchChatSnapshot(target) {
    const read = { targetKey: revisionKeyForTarget(target), revision: 0 };
    pendingEditorReads.add(read);
    let retried = false;
    return {
        // SQLite may have committed before the reply reaches JS. Wait only for
        // this chat's transport, never for a save queue or its conflict dialog.
        async waitForWrites() {
            const writes = [];
            for (const write of pendingChatWrites) {
                if (write.targetKey === read.targetKey) writes.push(write.operation);
            }
            if (writes.length) await Promise.allSettled(writes);
        },
        needsRefresh(payload) {
            const revision = getPayloadRevision(payload, target);
            if (!read.revision || (revision !== undefined && revision >= read.revision)) {
                pendingEditorReads.delete(read);
                return false;
            }
            if (retried) throw new Error('Chat changed repeatedly while loading. Please reopen the chat.');
            retried = true;
            return true;
        },
        close() {
            pendingEditorReads.delete(read);
        },
    };
}

function recordChatWrite(targetKey, revision) {
    if (!targetKey || !isValidRevision(revision)) return;
    for (const read of pendingEditorReads) {
        if (read.targetKey === targetKey) read.revision = Math.max(read.revision, revision);
    }
}

/**
 * Binds a loaded snapshot's revision as the current active chat session baseline.
 * Only call once the caller has confirmed this payload is becoming the active chat.
 */
export function acceptActiveChatRevision(target, payload, matchesRecords = undefined) {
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
        matchesRecords: matchesRecords ?? (records => records.length === payload.length
            && records.every((record, i) => record === JSON.stringify(payload[i]))),
        sessionToken: nextActiveChatSessionToken++,
        supersededBySync: false,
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
 * Marks the current chat session as replaced by an incoming sync snapshot.
 * The old revision remains pinned so queued writes cannot bypass SQLite CAS.
 * @returns {boolean}
 */
export function markActiveChatRevisionSupersededBySync() {
    if (!activeChatSession) return false;
    activeChatSession = {
        ...activeChatSession,
        sessionToken: nextActiveChatSessionToken++,
        supersededBySync: true,
    };
    return true;
}

/**
 * Returns whether the active target has been replaced by a sync snapshot.
 * @param {ChatRevisionSessionHandle | null | undefined} [session]
 * @returns {boolean}
 */
export function isActiveChatRevisionSupersededBySync(session = undefined) {
    if (activeChatSession?.supersededBySync !== true) return false;
    if (session == null) return true;
    return isRevisionSessionHandle(session) && activeChatSession.targetKey === session.targetKey;
}

/**
 * Returns true if `session` still corresponds to the currently active chat session.
 * @param {ChatRevisionSessionHandle | null | undefined} session
 * @returns {boolean}
 */
export function isActiveChatRevisionSession(session) {
    if (!isRevisionSessionHandle(session) || !activeChatSession) return false;
    if (activeChatSession.supersededBySync) return false;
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
 * Monotonically advances `activeChatSession.revision` after a native projection
 * bumps `chats.revision` in SQLite. Ignores missing/non-positive revisions and never
 * regresses a newer tracked revision.
 * @param {object | null | undefined} target
 * @param {unknown} nextRevision
 * @returns {boolean}
 */
export function advanceActiveChatRevision(target, nextRevision) {
    if (!isValidRevision(nextRevision) || nextRevision < 1) return false;
    const key = revisionKeyForTarget(target);
    recordChatWrite(key, nextRevision);
    if (!activeChatSession || activeChatSession.supersededBySync || !key || activeChatSession.targetKey !== key) return false;
    const pending = pendingPluginWrites.get(activeChatSession.sessionToken);
    if (pending) {
        // A newer projection can arrive before an older full-payload reply.
        // Resolve the message history first, then replay the newest projection.
        pending.projection = Math.max(pending.projection, nextRevision);
        return false;
    }
    // A projection event cannot reconcile a different plugin-written message history.
    if (activeChatSession.externalRevision > (activeChatSession.revision ?? -1)) {
        activeChatSession.externalRevision = Math.max(activeChatSession.externalRevision, nextRevision);
        return false;
    }
    if (activeChatSession.revision === undefined || nextRevision > activeChatSession.revision) {
        // Replace `activeChatSession` instead of mutating in place so pre-captured
        // queued `revisionSession` handles stay pinned to their pre-write revision
        // (cannot penetrate SQLite CAS), while preserving `sessionToken` so a 409
        // still routes to conflict recovery for the active chat.
        activeChatSession = {
            ...activeChatSession,
            revision: nextRevision,
        };
    }
    return true;
}

/**
 * Rebinds `activeChatSession` to a new target key when an external or compatibility-route
 * rename moves the currently active chat, preserving its tracked revision.
 * @param {object | null | undefined} fromTarget
 * @param {object | null | undefined} toTarget
 * @returns {boolean}
 */
export function rebindActiveChatRevisionTarget(fromTarget, toTarget) {
    if (!activeChatSession) return false;
    const fromKey = revisionKeyForTarget(fromTarget);
    const toKey = revisionKeyForTarget(toTarget);
    if (!fromKey || !toKey || activeChatSession.targetKey !== fromKey) return false;
    activeChatSession = {
        ...activeChatSession,
        targetKey: toKey,
        sessionToken: nextActiveChatSessionToken++,
    };
    return true;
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

function serializeChatMessageObject(message) {
    const text = serializeJson(message);
    if (text[0] !== '{') {
        throw new Error('Chat message must serialize to a JSON object');
    }
    return text;
}

function serializeOptionalMetadataArg({ chatMetadata = undefined, metadataJson = undefined } = {}) {
    if (metadataJson !== undefined && metadataJson !== null) {
        if (typeof metadataJson !== 'string' || metadataJson.trimStart()[0] !== '{') {
            throw new Error('Chat metadata JSON must be a serialized JSON object');
        }
        return { metadataJson };
    }
    if (chatMetadata !== undefined) {
        const text = serializeJson(chatMetadata);
        if (text[0] !== '{') {
            throw new Error('Chat metadata must serialize to a JSON object');
        }
        return { metadataJson: text };
    }
    return {};
}

function assertNonNegativeSafeInteger(value, label) {
    if (!Number.isSafeInteger(value) || value < 0) {
        throw new Error(`${label} must be a non-negative safe integer`);
    }
}

function resolveRevisionBinding({
    target,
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
    if (expectedRevision !== undefined) {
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

    return {
        targetKey,
        payload,
        payloadEntry,
        hasMatchingPayloadRevision,
        hasMatchingRevisionSession,
        revisionSession,
        boundActiveSession,
        expectedRevision: resolvedExpectedRevision,
    };
}

function advanceRevisionBinding(binding, result) {
    const nextRevision = isValidRevision(result?.revision) ? result.revision : undefined;
    recordChatWrite(binding.targetKey, nextRevision);
    if (binding.hasMatchingRevisionSession) {
        binding.revisionSession.advanceRevision(nextRevision);
    } else if (binding.boundActiveSession && !binding.boundActiveSession.supersededBySync) {
        binding.boundActiveSession.revision = nextRevision;
    } else if (binding.hasMatchingPayloadRevision && binding.payload && typeof binding.payload === 'object') {
        payloadRevisions.set(binding.payload, {
            target: binding.payloadEntry.target,
            targetKey: binding.targetKey,
            revision: nextRevision,
        });
    }
}

async function trackChatCommit(binding, operation) {
    const write = { targetKey: binding.targetKey, operation };
    pendingChatWrites.add(write);
    try {
        const result = await operation;
        advanceRevisionBinding(binding, result);
        return result;
    } finally {
        pendingChatWrites.delete(write);
    }
}

async function invokeDirectChatMutation({
    command,
    target,
    args,
    commitReason = 'mutation',
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    const binding = resolveRevisionBinding({
        target,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
    if (!Number.isSafeInteger(binding.expectedRevision) || binding.expectedRevision < 1) {
        throw Object.assign(
            new Error(`${command} requires expectedRevision (>= 1)`),
            { code: 'bad_request' },
        );
    }
    const invokeArgs = {
        target,
        ...args,
        ...(commitReason === undefined ? {} : { commitReason }),
        expectedRevision: binding.expectedRevision,
    };
    return trackChatCommit(binding, invokeChatCommit(command, invokeArgs));
}

/**
 * Appends a single message row to an existing chat via direct optimistic-locked IPC.
 * Captures the serialized message JSON (and optional metadata JSON) synchronously before awaiting transport.
 * @param {{
 *   target: object,
 *   message: object,
 *   chatMetadata?: object,
 *   metadataJson?: string,
 *   commitReason?: string,
 *   expectedRevision?: number,
 *   useActiveSessionRevision?: boolean,
 *   revisionSession?: ChatRevisionSessionHandle | null,
 * }} options
 */
export async function appendChatMessageCommit({
    target,
    message,
    chatMetadata = undefined,
    metadataJson = undefined,
    commitReason = 'mutation',
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    const messageJson = serializeChatMessageObject(message);
    const metadataArg = serializeOptionalMetadataArg({ chatMetadata, metadataJson });
    return invokeDirectChatMutation({
        command: 'append_chat_message',
        target,
        args: { messageJson, ...metadataArg },
        commitReason,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

/**
 * Updates a single persisted chat message row by 0-based `msgIdx` via direct optimistic-locked IPC.
 * Captures the serialized message JSON (and optional metadata JSON) synchronously before awaiting transport.
 * @param {{
 *   target: object,
 *   msgIdx: number,
 *   message: object,
 *   chatMetadata?: object,
 *   metadataJson?: string,
 *   commitReason?: string,
 *   expectedRevision?: number,
 *   useActiveSessionRevision?: boolean,
 *   revisionSession?: ChatRevisionSessionHandle | null,
 * }} options
 */
export async function updateChatMessageCommit({
    target,
    msgIdx,
    message,
    chatMetadata = undefined,
    metadataJson = undefined,
    commitReason = 'mutation',
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    assertNonNegativeSafeInteger(msgIdx, 'msgIdx');
    const messageJson = serializeChatMessageObject(message);
    const metadataArg = serializeOptionalMetadataArg({ chatMetadata, metadataJson });
    return invokeDirectChatMutation({
        command: 'update_chat_message',
        target,
        args: { msgIdx, messageJson, ...metadataArg },
        commitReason,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

/**
 * Deletes one or more persisted chat messages by 0-based `msgIndices` and compacts subsequent rows.
 * @param {{
 *   target: object,
 *   msgIndices: number[],
 *   chatMetadata?: object,
 *   metadataJson?: string,
 *   commitReason?: string,
 *   expectedRevision?: number,
 *   useActiveSessionRevision?: boolean,
 *   revisionSession?: ChatRevisionSessionHandle | null,
 * }} options
 */
export async function deleteChatMessagesCommit({
    target,
    msgIndices,
    chatMetadata = undefined,
    metadataJson = undefined,
    commitReason = 'mutation',
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    if (!Array.isArray(msgIndices) || msgIndices.length === 0) {
        throw new Error('msgIndices must be a non-empty array');
    }
    const normalizedIndices = msgIndices.map((idx) => {
        assertNonNegativeSafeInteger(idx, 'msgIdx');
        return idx;
    });
    const metadataArg = serializeOptionalMetadataArg({ chatMetadata, metadataJson });
    return invokeDirectChatMutation({
        command: 'delete_chat_messages',
        target,
        args: { msgIndices: normalizedIndices, ...metadataArg },
        commitReason,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

/**
 * Switches the active swipe on a single persisted chat message directly in SQLite.
 * @param {{
 *   target: object,
 *   msgIdx: number,
 *   swipeId: number,
 *   chatMetadata?: object,
 *   metadataJson?: string,
 *   commitReason?: string,
 *   expectedRevision?: number,
 *   useActiveSessionRevision?: boolean,
 *   revisionSession?: ChatRevisionSessionHandle | null,
 * }} options
 */
export async function switchChatSwipeCommit({
    target,
    msgIdx,
    swipeId,
    chatMetadata = undefined,
    metadataJson = undefined,
    commitReason = 'mutation',
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    assertNonNegativeSafeInteger(msgIdx, 'msgIdx');
    assertNonNegativeSafeInteger(swipeId, 'swipeId');
    const metadataArg = serializeOptionalMetadataArg({ chatMetadata, metadataJson });
    return invokeDirectChatMutation({
        command: 'switch_chat_swipe',
        target,
        args: { msgIdx, swipeId, ...metadataArg },
        commitReason,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

/**
 * Updates chat header metadata (or a single extension namespace) in one direct O(1) IPC call.
 * Captures the serialized metadata JSON synchronously before awaiting transport.
 * @param {{
 *   target: object,
 *   chatMetadata: any,
 *   namespace?: string | null,
 *   commitReason?: string,
 *   expectedRevision?: number,
 *   useActiveSessionRevision?: boolean,
 *   revisionSession?: ChatRevisionSessionHandle | null,
 * }} options
 */
export async function updateChatMetadataDirect({
    target,
    chatMetadata,
    namespace = undefined,
    commitReason = 'mutation',
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
}) {
    const metadataJson = serializeJson(chatMetadata);
    return invokeDirectChatMutation({
        command: 'update_chat_metadata',
        target,
        args: {
            metadataJson,
            ...(namespace === undefined || namespace === null ? {} : { namespace }),
        },
        commitReason,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

function latestKnownRevision(session) {
    const { revision, externalRevision } = session;
    if (externalRevision === undefined) return revision;
    return Math.max(revision ?? 0, externalRevision);
}

function reconcilePluginCommit(session, records, revision) {
    if (!isActiveChatRevisionSession(session) || !isValidRevision(revision)) return;
    const active = activeChatSession;
    if (revision <= (latestKnownRevision(active) ?? 0)) return;

    // Compare the exact serialized upload, not the caller's mutable array. Keep
    // queued handles pinned even if the editor and plugin agree at acknowledgement.
    let matches = false;
    try {
        matches = active.matchesRecords(records);
    } catch (error) {
        console.warn('Could not compare the saved plugin chat to the editor snapshot', error);
    }
    if (active !== activeChatSession) return;
    activeChatSession = matches
        ? { ...active, revision, externalRevision: undefined }
        : { ...active, externalRevision: revision };
}

export async function commitChatPayload({
    target,
    payload,
    force,
    commitReason,
    expectedRevision = undefined,
    useActiveSessionRevision = true,
    revisionSession = undefined,
    compatibilityWrite = false,
}) {
    const records = serializeChatPayload(payload);
    const coldSourceId = coldSourceForPayload(payload);
    const options = {
        target,
        operation: { kind: 'payload', force, ...(coldSourceId === undefined ? {} : { coldSourceId }) },
        records,
        commitReason,
        expectedRevision,
        force: Boolean(force),
        payload,
        useActiveSessionRevision: !compatibilityWrite && useActiveSessionRevision,
        revisionSession,
    };
    const session = compatibilityWrite ? captureActiveChatRevisionSession(target) : null;
    if (!session) return commitChatRecords(options);

    // A legacy request has no read token. Fence the upload against writes made
    // while it is in flight, without pretending to know when its data was read.
    if (!force && expectedRevision === undefined) {
        options.expectedRevision = latestKnownRevision(activeChatSession);
    }
    const pending = pendingPluginWrites.get(session.sessionToken) ?? { count: 0, projection: 0 };
    pendingPluginWrites.set(session.sessionToken, pending);
    pending.count++;
    try {
        const result = await commitChatRecords(options);
        reconcilePluginCommit(session, records, result?.revision);
        return result;
    } finally {
        if (--pending.count === 0) {
            pendingPluginWrites.delete(session.sessionToken);
            if (pending.projection && isActiveChatRevisionSession(session)) {
                advanceActiveChatRevision(target, pending.projection);
            }
        }
    }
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
    const binding = resolveRevisionBinding({
        target,
        expectedRevision,
        force,
        payload,
        useActiveSessionRevision,
        revisionSession,
    });

    const beginPayload = binding.expectedRevision === undefined
        ? { target, operation }
        : { target, operation, expectedRevision: binding.expectedRevision };
    return trackChatCommit(binding, commitChunkedDomain({
        invoke: invokeChatCommit,
        domain: 'chat',
        beginPayload,
        frames: maxChunkBytes => jsonlRecordsToByteChunks(records, { maxChunkBytes }),
        finishPayload: { commitReason },
    }));
}
