import { characterAvatarFileNameFromStem } from '/tauri/main/services/characters/character-identity.js';

export function readChatRecords({ json }, address) {
    const payload = json('/api/chats/get', address);
    if (Array.isArray(payload)) return payload;
    if (payload !== null && typeof payload === 'object' && Object.keys(payload).length === 0) return null;
    throw new Error(`Invalid chat payload for ${address.avatar_url}/${address.file_name}: expected records or {}`);
}

const READ_CHUNK_BYTES = 4 * 1024 * 1024;

export function createChatCommands(backend, resources) {
    return {
        open_chat_payload_jsonl: ({ target, allowNotFound }) => {
            if (target.kind !== 'character') throw { Unsupported: 'Mock Tauri host supports character chat reads' };
            const { characterId, fileName } = target;
            const payload = readChatRecords(backend, { avatar_url: characterAvatarFileNameFromStem(characterId), file_name: fileName });
            if (payload !== null) {
                return resources.open(new TextEncoder().encode(payload.map(record => JSON.stringify(record)).join('\n')), READ_CHUNK_BYTES);
            }
            if (allowNotFound) return null;
            throw { NotFound: `Chat not found: ${characterId}/${fileName}` };
        },
    };
}
