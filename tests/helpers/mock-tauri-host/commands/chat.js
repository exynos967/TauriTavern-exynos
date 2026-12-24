import { characterAvatarFileNameFromStem } from '/tauri/main/services/characters/character-identity.js';

export function readChatRecords({ json }, address) {
    const payload = json('/api/chats/get', address);
    if (Array.isArray(payload)) return payload;
    if (payload !== null && typeof payload === 'object' && Object.keys(payload).length === 0) return null;
    throw new Error(`Invalid chat payload for ${address.avatar_url}/${address.file_name}: expected records or {}`);
}

function chatRevisionKey(target) {
    if (!target || typeof target !== 'object') return '';
    if (target.kind === 'group') {
        return `group:${String(target.chatId ?? '').replace(/\.jsonl$/i, '')}`;
    }
    return `character:${String(target.characterId ?? '')}:${String(target.fileName ?? '').replace(/\.jsonl$/i, '')}`;
}

export function createChatRevisionState() {
    const revisions = new Map();
    return {
        getRevision(target, exists) {
            const key = chatRevisionKey(target);
            if (revisions.has(key)) return revisions.get(key);
            if (exists) {
                revisions.set(key, 1);
                return 1;
            }
            return 0;
        },
        assertExpectedRevision(target, expectedRevision, exists) {
            const current = this.getRevision(target, exists);
            if (expectedRevision !== undefined && expectedRevision !== null && expectedRevision !== current) {
                throw { Conflict: `Chat revision conflict: expected ${expectedRevision}, current ${current}` };
            }
            return current;
        },
        assertRequiredExpectedRevision(target, expectedRevision, exists, commandName = 'chat mutation') {
            if (!Number.isSafeInteger(expectedRevision) || expectedRevision < 1) {
                throw {
                    BadRequest: `${commandName} requires expectedRevision (>= 1)`,
                };
            }
            return this.assertExpectedRevision(target, expectedRevision, exists);
        },
        bumpRevision(target, current) {
            const key = chatRevisionKey(target);
            const next = current + 1;
            revisions.set(key, next);
            return next;
        },
    };
}

const READ_CHUNK_BYTES = 4 * 1024 * 1024;

export function createChatCommands(backend, resources, chatRevisions = createChatRevisionState()) {
    return {
        open_chat_payload_jsonl: ({ target, allowNotFound }) => {
            if (target.kind !== 'character') throw { Unsupported: 'Mock Tauri host supports character chat reads' };
            const { characterId, fileName } = target;
            const payload = readChatRecords(backend, { avatar_url: characterAvatarFileNameFromStem(characterId), file_name: fileName });
            if (payload !== null) {
                const readerId = resources.open(new TextEncoder().encode(payload.map(record => JSON.stringify(record)).join('\n')), READ_CHUNK_BYTES);
                return { readerId, revision: chatRevisions.getRevision(target, true) };
            }
            if (allowNotFound) return null;
            throw { NotFound: `Chat not found: ${characterId}/${fileName}` };
        },
        chat_api_handle: ({ request }) => {
            if (request?.action === 'get_character_integrity') {
                const fileName = String(request.fileName ?? '').replace(/\.jsonl$/i, '');
                const payload = readChatRecords(backend, {
                    avatar_url: characterAvatarFileNameFromStem(request.characterName),
                    file_name: fileName,
                });
                if (payload === null) {
                    throw { NotFound: `Chat not found: ${request.characterName}/${fileName}` };
                }
                return payload[0]?.chat_metadata?.integrity ?? null;
            }
            if (request?.action === 'get_metadata') {
                if (request.target?.kind !== 'character') {
                    throw { Unsupported: 'Mock Tauri host supports character chat metadata reads' };
                }
                const fileName = String(request.target.fileName ?? '').replace(/\.jsonl$/i, '');
                const payload = readChatRecords(backend, {
                    avatar_url: characterAvatarFileNameFromStem(request.target.characterId),
                    file_name: fileName,
                });
                if (payload === null) {
                    throw { NotFound: `Chat not found: ${request.target.characterId}/${fileName}` };
                }
                return payload[0]?.chat_metadata ?? {};
            }
            throw { Unsupported: `Mock Tauri host does not support chat_api_handle:${request?.action}` };
        },
    };
}
