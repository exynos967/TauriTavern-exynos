import { createByteCommits } from './byte-commit.js';
import { characterAvatarFileNameFromStem } from '/tauri/main/services/characters/character-identity.js';
import { createChatRevisionState, readChatRecords } from '../commands/chat.js';

function requireCharacterAddress(target) {
    if (target?.kind !== 'character') {
        throw { Unsupported: 'Mock Tauri host supports character chat commits' };
    }
    return { avatar_url: characterAvatarFileNameFromStem(target.characterId), file_name: target.fileName };
}

function parseMessageObject(messageJson) {
    let parsed;
    try {
        parsed = JSON.parse(messageJson);
    } catch (error) {
        throw { BadRequest: `Invalid chat message JSON: ${error?.message ?? error}` };
    }
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        throw { BadRequest: 'Chat message must be a JSON object' };
    }
    return parsed;
}

function parseOptionalMetadataObject(metadataJson) {
    if (metadataJson === undefined || metadataJson === null) {
        return null;
    }
    let parsed;
    try {
        parsed = JSON.parse(metadataJson);
    } catch (error) {
        throw { BadRequest: `Invalid chat metadata JSON: ${error?.message ?? error}` };
    }
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        throw { BadRequest: 'Chat metadata JSON must be an object' };
    }
    return parsed;
}

function applyOptionalMetadata(header, metadata) {
    if (!metadata) {
        return;
    }
    const existingIntegrity = header?.chat_metadata?.integrity;
    if (existingIntegrity != null && existingIntegrity !== metadata?.integrity) {
        throw { BadRequest: 'integrity' };
    }
    header.chat_metadata = metadata;
}

export function createChatChunkedCommitDomain(backend, chatRevisions = createChatRevisionState()) {
    const { request } = backend;
    const commits = createByteCommits();
    return {
        begin: ({ target, operation, expectedRevision }) => {
            if (target.kind !== 'character' || operation.coldSourceId != null) {
                throw { Unsupported: 'Mock Tauri host supports character chat commits without cold swipe resources' };
            }
            return commits.begin({ target, operation, expectedRevision });
        },
        append: commits.append,
        finish: args => {
            const { metadata: { target, operation, expectedRevision }, text } = commits.finish(args);
            const address = requireCharacterAddress(target);
            const current = readChatRecords(backend, address);
            const exists = current !== null && current.length > 0;
            const integrity = current?.[0]?.chat_metadata?.integrity;
            let chat;
            let force = false;
            switch (operation.kind) {
                case 'payload':
                    chat = text.split('\n').filter(Boolean).map(line => JSON.parse(line));
                    force = Boolean(operation.force);
                    break;
                case 'metadata':
                case 'metadataExtension': {
                    if (!exists) throw { NotFound: `Chat not found: ${target.fileName}` };
                    chat = current;
                    const metadata = JSON.parse(text);
                    const header = chat[0];
                    if (operation.kind === 'metadata') {
                        header.chat_metadata = metadata;
                    } else {
                        const extensions = header.chat_metadata.extensions ??= {};
                        if (metadata === null) delete extensions[operation.namespace];
                        else extensions[operation.namespace] = metadata;
                    }
                    break;
                }
                default: throw { BadRequest: `Unknown chat commit operation: ${operation.kind}` };
            }
            const currentRevision = force
                ? chatRevisions.getRevision(target, exists)
                : chatRevisions.assertExpectedRevision(target, expectedRevision, exists);
            if (!force && integrity != null && integrity !== chat[0]?.chat_metadata?.integrity) {
                throw { BadRequest: 'integrity' };
            }
            request('/api/chats/save', JSON.stringify({ ...address, chat, force }));
            return { revision: chatRevisions.bumpRevision(target, currentRevision) };
        },
        abort: commits.abort,
    };
}

export function createChatCommits(backend, chatRevisions = createChatRevisionState()) {
    const { request } = backend;

    function loadExistingChatForMutation(target, expectedRevision, commandName) {
        if (!Number.isSafeInteger(expectedRevision) || expectedRevision < 1) {
            throw { BadRequest: `${commandName} requires expectedRevision (>= 1)` };
        }
        const address = requireCharacterAddress(target);
        const current = readChatRecords(backend, address);
        if (current === null || current.length === 0) {
            throw { NotFound: `Chat not found: ${target.fileName}` };
        }
        const currentRevision = chatRevisions.assertRequiredExpectedRevision(target, expectedRevision, true, commandName);
        return { address, current, currentRevision };
    }

    return {
        append_chat_message: ({ target, messageJson, metadataJson, expectedRevision }) => {
            const { address, current, currentRevision } = loadExistingChatForMutation(target, expectedRevision, 'append_chat_message');
            if (typeof messageJson === 'string' && messageJson.includes('"tt_swipe_cold"')) {
                throw { BadRequest: 'Appended chat message cannot contain unloaded tt_swipe_cold placeholders' };
            }
            const message = parseMessageObject(messageJson);
            const metadata = parseOptionalMetadataObject(metadataJson);
            applyOptionalMetadata(current[0], metadata);
            current.push(message);
            request('/api/chats/save', JSON.stringify({ ...address, chat: current, force: true }));
            return { revision: chatRevisions.bumpRevision(target, currentRevision) };
        },
        update_chat_message: ({ target, msgIdx, messageJson, metadataJson, expectedRevision }) => {
            const { address, current, currentRevision } = loadExistingChatForMutation(target, expectedRevision, 'update_chat_message');
            const message = parseMessageObject(messageJson);
            const metadata = parseOptionalMetadataObject(metadataJson);
            if (!Number.isSafeInteger(msgIdx) || msgIdx < 0 || msgIdx >= current.length - 1) {
                throw { BadRequest: `Message index ${msgIdx} out of bounds for chat with ${current.length - 1} messages` };
            }
            applyOptionalMetadata(current[0], metadata);
            current[1 + msgIdx] = message;
            request('/api/chats/save', JSON.stringify({ ...address, chat: current, force: true }));
            return { revision: chatRevisions.bumpRevision(target, currentRevision) };
        },
        delete_chat_messages: ({ target, msgIndices, metadataJson, expectedRevision }) => {
            const { address, current, currentRevision } = loadExistingChatForMutation(target, expectedRevision, 'delete_chat_messages');
            if (!Array.isArray(msgIndices) || msgIndices.length === 0) {
                throw { BadRequest: 'msgIndices must not be empty' };
            }
            const metadata = parseOptionalMetadataObject(metadataJson);
            const messageCount = current.length - 1;
            const toDelete = new Set();
            for (const idx of msgIndices) {
                if (!Number.isSafeInteger(idx) || idx < 0 || idx >= messageCount) {
                    throw { BadRequest: `Message index ${idx} out of bounds for chat with ${messageCount} messages` };
                }
                toDelete.add(idx);
            }
            applyOptionalMetadata(current[0], metadata);
            const nextChat = [current[0], ...current.slice(1).filter((_, idx) => !toDelete.has(idx))];
            request('/api/chats/save', JSON.stringify({ ...address, chat: nextChat, force: true }));
            return { revision: chatRevisions.bumpRevision(target, currentRevision) };
        },
        switch_chat_swipe: ({ target, msgIdx, swipeId, metadataJson, expectedRevision }) => {
            const { address, current, currentRevision } = loadExistingChatForMutation(target, expectedRevision, 'switch_chat_swipe');
            const metadata = parseOptionalMetadataObject(metadataJson);
            if (!Number.isSafeInteger(msgIdx) || msgIdx < 0 || msgIdx >= current.length - 1) {
                throw { BadRequest: `Message index ${msgIdx} out of bounds for chat with ${current.length - 1} messages` };
            }
            const message = current[1 + msgIdx];
            if (!Array.isArray(message?.swipes) || !Number.isSafeInteger(swipeId) || swipeId < 0 || swipeId >= message.swipes.length || typeof message.swipes[swipeId] !== 'string') {
                throw { BadRequest: `Swipe index ${swipeId} is unavailable on message ${msgIdx}` };
            }
            applyOptionalMetadata(current[0], metadata);
            message.swipe_id = swipeId;
            message.mes = message.swipes[swipeId];
            const info = Array.isArray(message.swipe_info) ? message.swipe_info[swipeId] : null;
            if (info && typeof info === 'object' && !Array.isArray(info)) {
                if (info.send_date != null) message.send_date = info.send_date;
                else delete message.send_date;
                if (info.gen_started != null) message.gen_started = info.gen_started;
                else delete message.gen_started;
                if (info.gen_finished != null) message.gen_finished = info.gen_finished;
                else delete message.gen_finished;
                message.extra = info.extra && typeof info.extra === 'object' && !Array.isArray(info.extra)
                    ? structuredClone(info.extra)
                    : {};
            } else {
                delete message.send_date;
                delete message.gen_started;
                delete message.gen_finished;
                message.extra = {};
            }
            request('/api/chats/save', JSON.stringify({ ...address, chat: current, force: true }));
            return { revision: chatRevisions.bumpRevision(target, currentRevision) };
        },
        update_chat_metadata: ({ target, metadataJson, namespace, expectedRevision }) => {
            const { address, current, currentRevision } = loadExistingChatForMutation(target, expectedRevision, 'update_chat_metadata');
            const metadata = JSON.parse(metadataJson);
            const header = current[0];
            if (namespace != null) {
                const extensions = (header.chat_metadata ??= {}).extensions ??= {};
                if (metadata === null) delete extensions[namespace];
                else extensions[namespace] = metadata;
            } else {
                const existingIntegrity = header?.chat_metadata?.integrity;
                if (existingIntegrity != null && existingIntegrity !== metadata?.integrity) {
                    throw { BadRequest: 'integrity' };
                }
                header.chat_metadata = metadata;
            }
            request('/api/chats/save', JSON.stringify({ ...address, chat: current, force: false }));
            return { revision: chatRevisions.bumpRevision(target, currentRevision) };
        },
    };
}
