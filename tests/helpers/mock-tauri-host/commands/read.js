import { sha256 } from '/lib.js';
import { personaRecords } from '/tauri/main/kernel/persona-projection.js';
import { characterAvatarFileNameFromStem } from '/tauri/main/services/characters/character-identity.js';
import {
    SETTINGS_SECTION_KEYS,
    canonicalSectionJson,
    partitionSettingsIntoSections,
} from '../protocols/settings-sections.js';

export function settingsRevision(settings) {
    let parsed = {};
    try {
        parsed = typeof settings === 'string' ? JSON.parse(settings) : (settings ?? {});
    } catch {
        parsed = {};
    }
    const sections = partitionSettingsIntoSections(parsed);
    const section_hashes = {};
    for (const key of SETTINGS_SECTION_KEYS) {
        section_hashes[key] = sha256(canonicalSectionJson(sections[key]));
    }
    return {
        hash_algorithm: 'mock-tauri-host-settings-sha256-v1',
        settings_hash: sha256(typeof settings === 'string' ? settings : JSON.stringify(parsed)),
        section_hashes,
    };
}

function characterDto(character) {
    return { ...character, extensions: character.data?.extensions, json_data: character.json_data ?? null };
}

export function readCharacter({ json }, name) {
    const avatar = characterAvatarFileNameFromStem(name);
    const character = json('/api/characters/get', { avatar_url: avatar });
    if (typeof character.json_data !== 'string') throw new Error(`/api/characters/get (${avatar}): expected raw card text in json_data`);
    return characterDto(character);
}

const WORLD_INFO_READ_CHUNK_BYTES = 4 * 1024 * 1024;

export function createReadCommands(backend, resources, worldInfoState = null) {
    const { json } = backend;
    return {
        get_client_version: () => json('/version', undefined, 'GET'),
        agent_run_handle: ({ request }) => {
            if (request?.action === 'list_active_runs') return [];
            throw { Unsupported: `Mock Tauri host does not support agent_run_handle:${request?.action}` };
        },
        get_bootstrap_metadata: () => ({
            characters: json('/api/characters/all').map(characterDto), groups: json('/api/groups/all'),
            avatars: json('/api/avatars/get'), secret_state: json('/api/secrets/read'),
            available_chat_completion_sources: 'all',
            available_text_completion_types: 'all',
            supports_native_chat_compiler: false,
        }),
        get_sillytavern_settings: () => {
            const response = json('/api/settings/get');
            response.tauritavern_settings_revision = settingsRevision(response.settings);
            return new TextEncoder().encode(JSON.stringify(response));
        },
        get_personas: () => personaRecords(JSON.parse(json('/api/settings/get').settings)),
        secret_handle: ({ request }) => {
            if (request?.action === 'read_state') return json('/api/secrets/read');
            throw { Unsupported: `Mock Tauri host does not support secret_handle:${request?.action}` };
        },
        group_handle: ({ request }) => {
            if (request?.action === 'get_all') return json('/api/groups/all');
            throw { Unsupported: `Mock Tauri host does not support group_handle:${request?.action}` };
        },
        get_character: ({ name }) => readCharacter(backend, name),
        get_character_chats_by_id: ({ dto }) => {
            const chats = json('/api/characters/chats', { avatar_url: characterAvatarFileNameFromStem(dto.name), simple: dto.simple });
            if (!Array.isArray(chats)) throw new Error('/api/characters/chats: expected an array');
            return chats.map(chat => ({
                file_name: chat.file_name, file_size: chat.file_size, chat_items: chat.chat_items,
                last_message: chat.mes, last_message_date: chat.last_mes,
            }));
        },
        get_all_backgrounds: () => json('/api/backgrounds/all').images,
        image_metadata_handle: ({ request }) => {
            if (request?.action === 'get_background_folders') return json('/api/backgrounds/folders');
            throw { Unsupported: `Mock Tauri host does not support image_metadata_handle:${request?.action}` };
        },
        get_all_background_metadata: args => json('/api/image-metadata/all', args),
        get_world_info: ({ dto }) => new TextEncoder().encode(JSON.stringify(json('/api/worldinfo/get', dto))),
        open_world_info_json: ({ dto }) => {
            const bytes = new TextEncoder().encode(JSON.stringify(json('/api/worldinfo/get', dto)));
            const revision = worldInfoState ? worldInfoState.getRevision(dto.name) : 0;
            return { readerId: resources.open(bytes, WORLD_INFO_READ_CHUNK_BYTES), revision };
        },
    };
}
