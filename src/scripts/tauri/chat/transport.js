import { invoke } from '../../../tauri-bridge.js';
import { createAbortError } from '../../../tauri/main/kernel/abort-error.js';
import { stripJsonl } from '../../../tauri/main/kernel/chat-utils.js';
import {
    characterStemFromAvatarFileName,
    hasCharacterAvatarIdentity,
} from '../../../tauri/main/services/characters/character-identity.js';
import { createByteStreamService } from '../../../tauri/main/services/files/byte-stream-service.js';
import {
    appendChatMessageCommit,
    attachPayloadRevision,
    commitChatMetadata,
    commitChatPayload,
    deleteChatMessagesCommit,
    switchChatSwipeCommit,
    updateChatMessageCommit,
    updateChatMetadataDirect,
} from './commit.js';
import { jsonlStreamToPayload } from './jsonl.js';
import { loadColdChatPayload } from './cold-swipes.js';

const { createByteStream } = createByteStreamService({ invoke });

export const CHAT_COMMIT_REASON = Object.freeze({
    MUTATION: 'mutation',
    PROVIDER_BARRIER: 'providerBarrier',
    GENERATION_CHECKPOINT: 'generationCheckpoint',
    MAINTENANCE: 'maintenance',
});

export function normalizeChatFileName(fileName) {
    return stripJsonl(fileName);
}

/**
 * Chat folders are keyed by the character avatar filename stem.
 * avatarUrl is SillyTavern's avatar_url API field, not a browser asset URL.
 */
export function resolveCharacterDirectoryId(characterName, avatarUrl) {
    if (hasCharacterAvatarIdentity(avatarUrl)) {
        return characterStemFromAvatarFileName(avatarUrl, 'avatar_url', { required: true });
    }

    return String(characterName || '').trim();
}

export function buildCharacterChatTarget({ characterName, avatarUrl, fileName }) {
    const characterId = resolveCharacterDirectoryId(characterName, avatarUrl);
    const normalizedFile = normalizeChatFileName(fileName);
    if (!characterId || !normalizedFile.trim()) {
        throw new Error('Invalid character chat target');
    }
    return { kind: 'character', characterId, fileName: normalizedFile };
}

export function buildGroupChatTarget(id) {
    const chatId = normalizeChatFileName(id);
    if (!chatId.trim()) {
        throw new Error('Invalid group chat target');
    }
    return { kind: 'group', chatId };
}

function abortErrorForSignal(signal) {
    return signal?.reason !== undefined ? signal.reason : createAbortError();
}

function closeReaderBestEffort(rid) {
    if (rid === undefined || rid === null) return Promise.resolve();
    return invoke('plugin:resources|close', { rid }).catch(() => {
        // ignore cleanup errors on abort
    });
}

async function loadChatPayload(target, allowNotFound, { signal = undefined } = {}) {
    if (signal?.aborted) {
        throw abortErrorForSignal(signal);
    }
    const opened = await invoke('open_chat_payload_jsonl', { target, allowNotFound });
    if (opened === null || opened === undefined) {
        if (signal?.aborted) {
            throw abortErrorForSignal(signal);
        }
        const payload = [];
        attachPayloadRevision(payload, target, 0);
        return payload;
    }
    const rid = typeof opened === 'object' ? opened.readerId : opened;
    if (signal?.aborted) {
        await closeReaderBestEffort(rid);
        throw abortErrorForSignal(signal);
    }
    const revision = typeof opened === 'object' && Number.isSafeInteger(opened.revision) && opened.revision >= 0
        ? opened.revision
        : undefined;
    const payload = await jsonlStreamToPayload(createByteStream(rid, { signal }), { signal });
    if (signal?.aborted) {
        throw abortErrorForSignal(signal);
    }
    attachPayloadRevision(payload, target, revision);
    return payload;
}

export async function loadCharacterChatPayload({ characterName, avatarUrl, fileName, allowNotFound = false, coldSwipes = false, signal = undefined }) {
    const target = buildCharacterChatTarget({ characterName, avatarUrl, fileName });
    return coldSwipes
        ? loadColdChatPayload(target, allowNotFound, { signal })
        : loadChatPayload(target, allowNotFound, { signal });
}

export async function saveCharacterChatPayload({ characterName, avatarUrl, fileName, payload, force = false, commitReason = CHAT_COMMIT_REASON.MUTATION, expectedRevision = undefined, useActiveSessionRevision = true, revisionSession = undefined }) {
    return await commitChatPayload({
        target: buildCharacterChatTarget({ characterName, avatarUrl, fileName }),
        payload,
        force,
        commitReason,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

export async function saveCharacterChatMetadata({ characterName, avatarUrl, fileName, chatMetadata, expectedRevision = undefined, useActiveSessionRevision = true, revisionSession = undefined }) {
    return await commitChatMetadata({
        target: buildCharacterChatTarget({ characterName, avatarUrl, fileName }),
        chatMetadata,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

export async function loadGroupChatPayload({ id, allowNotFound = false, coldSwipes = false, signal = undefined }) {
    const target = buildGroupChatTarget(id);
    return coldSwipes
        ? loadColdChatPayload(target, allowNotFound, { signal })
        : loadChatPayload(target, allowNotFound, { signal });
}

export async function saveGroupChatPayload({ id, payload, force = false, commitReason = CHAT_COMMIT_REASON.MUTATION, expectedRevision = undefined, useActiveSessionRevision = true, revisionSession = undefined }) {
    return await commitChatPayload({
        target: buildGroupChatTarget(id),
        payload,
        force,
        commitReason,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

export async function saveGroupChatMetadata({ id, chatMetadata, expectedRevision = undefined, useActiveSessionRevision = true, revisionSession = undefined }) {
    return await commitChatMetadata({
        target: buildGroupChatTarget(id),
        chatMetadata,
        expectedRevision,
        useActiveSessionRevision,
        revisionSession,
    });
}

export {
    appendChatMessageCommit,
    updateChatMessageCommit,
    deleteChatMessagesCommit,
    switchChatSwipeCommit,
    updateChatMetadataDirect,
};
