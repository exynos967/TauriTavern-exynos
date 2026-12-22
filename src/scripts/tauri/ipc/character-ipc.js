// @ts-check

import { normalizeBinaryPayload, sanitizeAttachmentFileName } from '../../../tauri/main/binary-utils.js';
import { getActiveHostContext } from '../../../tauri/main/context/runtime-context.js';
import { ensureJsonl, stripJsonl } from '../../../tauri/main/kernel/chat-utils.js';
import {
    CHARACTER_CREATE_WARNINGS,
    createCharacterCreateService,
} from '../../../tauri/main/services/characters/character-create-service.js';
import { createCharacterFormService } from '../../../tauri/main/services/characters/character-form-service.js';
import { assertCharacterAvatarFileName } from '../../../tauri/main/services/characters/character-identity.js';
import { createCharacterService } from '../../../tauri/main/services/characters/character-service.js';
import { createUploadService } from '../../../tauri/main/services/uploads/upload-service.js';
import { commandErrorStatus, getCommandErrorMessage } from '../../util/command-error-utils.js';
import { hostInvoke } from '../host-invoke.js';

export { CHARACTER_CREATE_WARNINGS };

/**
 * @typedef {import('../../../tauri/main/context/types.js').TauriMainContext} TauriMainContext
 * @typedef {import('../../../tauri/main/context/types.js').MaterializeUploadFileFn} MaterializeUploadFileFn
 * @typedef {import('../../../tauri/main/context/types.js').AdoptStagedFileFn} AdoptStagedFileFn
 * @typedef {import('../../../tauri/main/context/types.js').CharacterCreateOutcome} CharacterCreateOutcome
 * @typedef {import('../../../tauri/main/context/types.js').CharacterCreateWarning} CharacterCreateWarning
 *
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} InvokeFn
 *
 * @typedef {{
 *   context?: Partial<TauriMainContext> | null | undefined;
 *   invoke?: InvokeFn | undefined;
 *   safeInvoke?: ((command: any, args?: any) => Promise<any>) | undefined;
 *   rawInvoke?: ((command: any, args?: any, options?: { headers?: HeadersInit }) => Promise<any>) | undefined;
 *   normalizeCharacter?: ((character: any) => any) | undefined;
 *   getAllCharacters?: (() => Promise<any[]>) | undefined;
 *   getSingleCharacter?: ((body: any) => Promise<any | null>) | undefined;
 *   invalidateCharacterCache?: (() => void) | undefined;
 *   resolveCharacterId?: ((options?: { avatar?: any; fallbackName?: string }) => Promise<string | null>) | undefined;
 *   resolveExistingCharacterId?: ((options?: { avatar?: any; fallbackName?: string }) => Promise<string | null>) | undefined;
 *   createCharacterFromForm?: ((formData: FormData, requestUrl: URL) => Promise<CharacterCreateOutcome>) | undefined;
 *   createCharacterFromPayload?: ((payload: Record<string, any>) => Promise<CharacterCreateOutcome>) | undefined;
 *   editCharacterFromForm?: ((formData: FormData, requestUrl: URL) => Promise<void>) | undefined;
 *   editCharacterAvatarFromForm?: ((formData: FormData, requestUrl: URL) => Promise<void>) | undefined;
 *   materializeUploadFile?: MaterializeUploadFileFn | undefined;
 *   adoptStagedFile?: AdoptStagedFileFn | undefined;
 *   ensureJsonl?: ((fileName: string) => string) | undefined;
 *   stripJsonl?: ((fileName: string) => string) | undefined;
 * }} CharacterIpcDeps
 *
 * @typedef {CharacterIpcDeps & {
 *   crop?: Record<string, any> | string | null | undefined;
 *   requestUrl?: URL | undefined;
 * }} CharacterFormIpcOptions
 *
 * @typedef {{
 *   avatar_url?: unknown;
 *   avatar?: unknown;
 *   name?: string | undefined;
 *   ch_name?: string | undefined;
 * }} CharacterLookupQuery
 *
 * @typedef {CharacterLookupQuery & {
 *   simple?: boolean | undefined;
 * }} CharacterChatsQuery
 *
 * @typedef {{
 *   file_id: string;
 *   file_name: string;
 *   file_size: any;
 *   chat_items: number;
 *   message_count: number;
 *   mes: string;
 *   last_message: string;
 *   preview_message: string;
 *   last_mes: any;
 * }} CharacterChatSummary
 *
 * @typedef {{
 *   avatar: string;
 *   character: any;
 *   warnings: CharacterCreateWarning[];
 * }} CharacterCreateResult
 *
 * @typedef {{
 *   file_name: string;
 *   replaced: boolean;
 *   character: any;
 *   lorebook: any;
 *   post_import: {
 *     has_agent_profiles: boolean;
 *     has_agent_skills: boolean;
 *   };
 * }} CharacterImportResult
 *
 * @typedef {{
 *   blob: Blob;
 *   bytes: Uint8Array;
 *   contentType: 'image/png' | 'application/json';
 *   fileName: string;
 * }} CharacterExportResult
 */

/**
 * @param {unknown} value
 * @returns {Record<string, any> | null}
 */
function asPlainObjectOrNull(value) {
    return value && typeof value === 'object' && !Array.isArray(value)
        ? /** @type {Record<string, any>} */ (value)
        : null;
}

/**
 * @param {unknown} value
 * @param {string} key
 * @returns {boolean}
 */
function hasOwn(value, key) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value)
        && Object.prototype.hasOwnProperty.call(value, key));
}

/**
 * @param {string} message
 * @param {number} status
 * @param {unknown} [cause]
 * @returns {Error & { status: number }}
 */
function createCharacterIpcError(message, status, cause) {
    const error = /** @type {Error & { status: number }} */ (
        cause === undefined ? new Error(message) : new Error(message, { cause })
    );
    error.status = status;
    return error;
}

/**
 * @param {string} path
 * @param {{ crop?: Record<string, any> | string | null | undefined; requestUrl?: URL | undefined }} [options]
 * @returns {URL}
 */
function buildCharacterRequestUrl(path, options = {}) {
    if (options.requestUrl instanceof URL) {
        return options.requestUrl;
    }

    const url = new URL(`http://localhost${path}`);
    if (options.crop !== undefined && options.crop !== null) {
        const serialized = typeof options.crop === 'string'
            ? options.crop
            : JSON.stringify(options.crop);
        if (serialized) {
            url.searchParams.set('crop', serialized);
        }
    }
    return url;
}

/**
 * @param {Record<string, any> | null | undefined} body
 * @returns {unknown}
 */
function pickAvatarIdentity(body) {
    if (hasOwn(body, 'avatar_url')) return body?.avatar_url;
    if (hasOwn(body, 'avatar')) return body?.avatar;
    return undefined;
}

/**
 * @param {Record<string, any>} body
 * @returns {Record<string, any>}
 */
function buildCharacterMergeUpdate(body) {
    const update = { ...body };
    if (!hasOwn(update, 'avatar') && update.avatar_url !== undefined) {
        update.avatar = update.avatar_url;
    }
    delete update.avatar_url;
    return update;
}

/**
 * @param {any} character
 * @param {'agentProfiles' | 'skills'} field
 * @returns {boolean}
 */
function hasCharacterEmbeddedAgentAsset(character, field) {
    const sources = [
        character?.data?.extensions?.tauritavern,
        character?.extensions?.tauritavern,
    ];
    return sources.some(source => source && typeof source === 'object' && !Array.isArray(source)
        && source[field] !== undefined && source[field] !== null);
}

/**
 * Resolves the active singleton `TauriMainContext` services in production while
 * allowing unit tests to inject custom `deps` without mutating host state.
 *
 * @param {CharacterIpcDeps} [deps]
 */
function resolveCharacterRuntime(deps = {}) {
    const useHostContext = deps.context === undefined && !deps.safeInvoke && !deps.invoke;
    const hostContext = deps.context !== undefined
        ? deps.context
        : (useHostContext ? getActiveHostContext() : null);

    /** @type {(command: any, args?: any) => Promise<any>} */
    const safeInvoke = deps.safeInvoke ?? deps.invoke ?? hostContext?.safeInvoke ?? hostInvoke;
    /** @type {(command: any, args?: any, options?: { headers?: HeadersInit }) => Promise<any>} */
    const rawInvoke = deps.rawInvoke ?? deps.invoke ?? hostContext?.invokeTransport ?? safeInvoke;

    /** @type {ReturnType<typeof createCharacterService> | null} */
    let characterService = null;
    const getCharacterService = () => {
        if (!characterService) {
            characterService = createCharacterService({ safeInvoke: /** @type {any} */ (safeInvoke) });
        }
        return characterService;
    };

    /** @type {ReturnType<typeof createUploadService> | null} */
    let uploadService = null;
    const getUploadService = () => {
        if (!uploadService) {
            uploadService = createUploadService({
                safeInvoke: /** @type {any} */ (safeInvoke),
                invoke: /** @type {any} */ (rawInvoke),
            });
        }
        return uploadService;
    };

    /** @type {MaterializeUploadFileFn} */
    const materializeUploadFile = deps.materializeUploadFile
        ?? hostContext?.materializeUploadFile
        ?? ((file, options) => getUploadService().materializeUploadFile(file, options));

    /** @type {AdoptStagedFileFn} */
    const adoptStagedFile = deps.adoptStagedFile
        ?? hostContext?.adoptStagedFile
        ?? ((filePath) => getUploadService().adoptStagedFile(filePath));

    /** @type {(options?: { avatar?: any; fallbackName?: string }) => Promise<string | null>} */
    const resolveCharacterId = deps.resolveCharacterId
        ?? hostContext?.resolveCharacterId
        ?? ((options) => getCharacterService().resolveCharacterId(options));

    /** @type {(options?: { avatar?: any; fallbackName?: string }) => Promise<string | null>} */
    const resolveExistingCharacterId = deps.resolveExistingCharacterId
        ?? hostContext?.resolveExistingCharacterId
        ?? ((options) => getCharacterService().resolveExistingCharacterId(options));

    /** @type {ReturnType<typeof createCharacterCreateService> | null} */
    let createService = null;
    const getCreateService = () => {
        if (!createService) {
            createService = createCharacterCreateService({
                safeInvoke: /** @type {any} */ (safeInvoke),
                materializeUploadFile,
            });
        }
        return createService;
    };

    /** @type {ReturnType<typeof createCharacterFormService> | null} */
    let formService = null;
    const getFormService = () => {
        if (!formService) {
            formService = createCharacterFormService({
                safeInvoke: /** @type {any} */ (safeInvoke),
                resolveCharacterId,
                resolveExistingCharacterId,
                materializeUploadFile,
            });
        }
        return formService;
    };

    return {
        safeInvoke,
        normalizeCharacter: deps.normalizeCharacter
            ?? hostContext?.normalizeCharacter
            ?? ((character) => getCharacterService().normalizeCharacter(character)),
        getAllCharacters: deps.getAllCharacters
            ?? hostContext?.getAllCharacters
            ?? (() => getCharacterService().getAllCharacters()),
        getSingleCharacter: deps.getSingleCharacter
            ?? hostContext?.getSingleCharacter
            ?? ((body) => getCharacterService().getSingleCharacter(body)),
        invalidateCharacterCache: deps.invalidateCharacterCache
            ?? hostContext?.invalidateCharacterCache
            ?? (() => {
                characterService?.invalidateCharacterCache();
            }),
        resolveCharacterId,
        resolveExistingCharacterId,
        createCharacterFromForm: deps.createCharacterFromForm
            ?? hostContext?.createCharacterFromForm
            ?? ((formData, requestUrl) => getCreateService().createCharacterFromForm(formData, requestUrl)),
        createCharacterFromPayload: deps.createCharacterFromPayload
            ?? hostContext?.createCharacterFromPayload
            ?? ((payload) => getCreateService().createCharacterFromPayload(payload)),
        editCharacterFromForm: deps.editCharacterFromForm
            ?? hostContext?.editCharacterFromForm
            ?? ((formData, requestUrl) => getFormService().editCharacterFromForm(formData, requestUrl)),
        editCharacterAvatarFromForm: deps.editCharacterAvatarFromForm
            ?? hostContext?.editCharacterAvatarFromForm
            ?? ((formData, requestUrl) => getFormService().editCharacterAvatarFromForm(formData, requestUrl)),
        materializeUploadFile,
        adoptStagedFile,
        ensureJsonl: deps.ensureJsonl ?? hostContext?.ensureJsonl ?? ensureJsonl,
        stripJsonl: deps.stripJsonl ?? hostContext?.stripJsonl ?? stripJsonl,
    };
}

/**
 * @param {(options?: { avatar?: any; fallbackName?: string }) => Promise<string | null>} resolveFn
 * @param {{ avatar?: unknown; fallbackName?: unknown }} options
 * @returns {Promise<string | null>}
 */
async function resolveCharacterIdStrict(resolveFn, { avatar, fallbackName }) {
    /** @type {{ avatar?: any; fallbackName?: string }} */
    const normalizedOptions = {};
    if (avatar !== undefined) {
        normalizedOptions.avatar = avatar;
    }
    if (typeof fallbackName === 'string' && fallbackName.length > 0) {
        normalizedOptions.fallbackName = fallbackName;
    }

    try {
        return await resolveFn(normalizedOptions);
    } catch (error) {
        if (commandErrorStatus(error) === 400) {
            throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
        }
        throw error;
    }
}

/**
 * Lists all characters (shallow normalized entries) using the shared host character index.
 *
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<any[]>}
 */
export async function getAllCharactersList(deps = {}) {
    const runtime = resolveCharacterRuntime(deps);
    return await runtime.getAllCharacters();
}

/**
 * Reads a single full normalized character card by exact avatar filename or query object.
 *
 * @param {string | CharacterLookupQuery} avatarUrlOrQuery
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<any>}
 */
export async function getCharacterByAvatar(avatarUrlOrQuery, deps = {}) {
    const runtime = resolveCharacterRuntime(deps);
    const body = typeof avatarUrlOrQuery === 'string'
        ? { avatar_url: avatarUrlOrQuery }
        : (asPlainObjectOrNull(avatarUrlOrQuery) ?? { avatar_url: avatarUrlOrQuery });

    let character;
    try {
        character = await runtime.getSingleCharacter(body);
    } catch (error) {
        if (commandErrorStatus(error) === 400) {
            throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
        }
        throw error;
    }

    if (!character) {
        throw createCharacterIpcError('Character not found', 404);
    }

    return character;
}

/**
 * Lists persisted chats for a character by exact avatar filename or query object.
 *
 * @param {string | CharacterChatsQuery} avatarUrlOrQuery
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<CharacterChatSummary[]>}
 */
export async function getCharacterChats(avatarUrlOrQuery, deps = {}) {
    const runtime = resolveCharacterRuntime(deps);
    const body = typeof avatarUrlOrQuery === 'string'
        ? { avatar_url: avatarUrlOrQuery }
        : (asPlainObjectOrNull(avatarUrlOrQuery) ?? {});

    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar: pickAvatarIdentity(body),
        fallbackName: body.ch_name || body.name,
    });
    if (!characterId) {
        return [];
    }

    const chats = await runtime.safeInvoke('get_character_chats_by_id', {
        dto: { name: characterId, simple: Boolean(body.simple) },
    });

    return Array.isArray(chats)
        ? chats.map((chat) => {
            const fileName = runtime.ensureJsonl(chat.file_name);
            const chatItems = Number(chat.chat_items || 0);
            const lastMessage = String(chat.last_message || '');
            return {
                file_id: runtime.stripJsonl(fileName),
                file_name: fileName,
                file_size: chat.file_size,
                chat_items: chatItems,
                message_count: chatItems,
                mes: lastMessage,
                last_message: lastMessage,
                preview_message: lastMessage,
                last_mes: chat.last_message_date,
            };
        })
        : [];
}

/**
 * Creates a character from either multipart `FormData` or an upstream JSON payload object,
 * invalidates the character index cache, and returns `{ avatar, character, warnings }`.
 *
 * @param {FormData | Record<string, any>} formDataOrPayload
 * @param {CharacterFormIpcOptions} [options]
 * @returns {Promise<CharacterCreateResult>}
 */
export async function createCharacter(formDataOrPayload, options = {}) {
    const runtime = resolveCharacterRuntime(options);
    let outcome;
    if (formDataOrPayload instanceof FormData) {
        const requestUrl = buildCharacterRequestUrl('/api/characters/create', options);
        outcome = await runtime.createCharacterFromForm(formDataOrPayload, requestUrl);
    } else {
        const payload = asPlainObjectOrNull(formDataOrPayload);
        if (!payload) {
            throw createCharacterIpcError('Expected character FormData or JSON object payload', 400);
        }
        outcome = await runtime.createCharacterFromPayload(payload);
    }

    runtime.invalidateCharacterCache();
    return {
        avatar: String(outcome?.character?.avatar || ''),
        character: outcome?.character ?? null,
        warnings: Array.isArray(outcome?.warnings) ? outcome.warnings : [],
    };
}

/**
 * Updates an existing character from multipart `FormData` and invalidates the character cache.
 *
 * @param {FormData} formData
 * @param {CharacterFormIpcOptions} [options]
 * @returns {Promise<{ ok: true }>}
 */
export async function editCharacter(formData, options = {}) {
    if (!(formData instanceof FormData)) {
        throw createCharacterIpcError('Expected multipart form data', 400);
    }

    const runtime = resolveCharacterRuntime(options);
    const requestUrl = buildCharacterRequestUrl('/api/characters/edit', options);
    try {
        await runtime.editCharacterFromForm(formData, requestUrl);
    } catch (error) {
        if (commandErrorStatus(error) === 400) {
            throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
        }
        throw error;
    }

    runtime.invalidateCharacterCache();
    return { ok: true };
}

/**
 * Replaces a character's avatar image from multipart `FormData` and invalidates the character cache.
 *
 * @param {FormData} formData
 * @param {CharacterFormIpcOptions} [options]
 * @returns {Promise<{ ok: true }>}
 */
export async function editCharacterAvatar(formData, options = {}) {
    if (!(formData instanceof FormData)) {
        throw createCharacterIpcError('Expected multipart form data', 400);
    }

    const runtime = resolveCharacterRuntime(options);
    const requestUrl = buildCharacterRequestUrl('/api/characters/edit-avatar', options);
    try {
        await runtime.editCharacterAvatarFromForm(formData, requestUrl);
    } catch (error) {
        if (commandErrorStatus(error) === 400) {
            throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
        }
        throw error;
    }

    runtime.invalidateCharacterCache();
    return { ok: true };
}

/**
 * Deletes a character by exact avatar identity (or fallback name), optionally deleting its chats.
 *
 * @param {{ avatar_url?: unknown; name?: string | undefined; delete_chats?: boolean | undefined }} [params]
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteCharacterByAvatar(params = {}, deps = {}) {
    const runtime = resolveCharacterRuntime(deps);
    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar: params?.avatar_url,
        fallbackName: params?.name,
    });
    if (!characterId) {
        throw createCharacterIpcError('Character not found', 404);
    }

    await runtime.safeInvoke('delete_character', {
        dto: { name: characterId, delete_chats: Boolean(params?.delete_chats) },
    });
    runtime.invalidateCharacterCache();
    return { ok: true };
}

/**
 * Renames a character by exact avatar identity and returns the normalized updated character.
 *
 * @param {{ avatar_url?: unknown; new_name?: string | undefined }} [params]
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<any>}
 */
export async function renameCharacterByAvatar(params = {}, deps = {}) {
    const runtime = resolveCharacterRuntime(deps);
    const newName = params?.new_name || '';
    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar: params?.avatar_url,
    });
    if (!characterId || !newName) {
        throw createCharacterIpcError('Character rename payload is invalid', 400);
    }

    const renamed = await runtime.safeInvoke('rename_character', {
        dto: { old_name: characterId, new_name: newName },
    });
    const normalized = runtime.normalizeCharacter(renamed);
    runtime.invalidateCharacterCache();
    return normalized;
}

/**
 * Duplicates an existing character by exact avatar filename and returns `{ path }`.
 *
 * @param {{ avatar_url?: unknown } | string} params
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<{ path: string }>}
 */
export async function duplicateCharacterByAvatar(params, deps = {}) {
    const avatarUrl = typeof params === 'string' ? params : params?.avatar_url;
    if (!avatarUrl) {
        throw createCharacterIpcError('avatar URL not found', 400);
    }

    let avatar;
    try {
        avatar = assertCharacterAvatarFileName(avatarUrl, 'avatar_url', { required: true });
    } catch (error) {
        throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
    }

    const runtime = resolveCharacterRuntime(deps);
    const characterId = await resolveCharacterIdStrict(runtime.resolveExistingCharacterId, { avatar });
    if (!characterId) {
        throw createCharacterIpcError('Character not found', 404);
    }

    const created = await runtime.safeInvoke('duplicate_character', { dto: { name: characterId } });
    const normalized = runtime.normalizeCharacter(created);
    runtime.invalidateCharacterCache();
    return { path: String(normalized?.avatar || '') };
}

/**
 * Merges character card attributes for either a single character or a bulk avatar batch
 * (`Array.isArray(payload.avatars)`), invalidating the character cache on success.
 *
 * @param {Record<string, any>} payload
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<any>}
 */
export async function mergeCharacterAttributes(payload, deps = {}) {
    const body = asPlainObjectOrNull(payload);
    if (!body) {
        throw createCharacterIpcError('Expected JSON object body', 400);
    }

    const runtime = resolveCharacterRuntime(deps);

    if (Array.isArray(body.avatars)) {
        if (!asPlainObjectOrNull(body.data)) {
            throw createCharacterIpcError('No valid update data provided.', 400);
        }

        let avatars = body.avatars;
        if (avatars.length > 0) {
            try {
                avatars = avatars.map((avatar, index) =>
                    assertCharacterAvatarFileName(avatar, `avatars[${index}]`, { required: true }));
            } catch (error) {
                throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
            }
        }

        const result = await runtime.safeInvoke('bulk_merge_character_card_data', {
            dto: { avatars, data_json: JSON.stringify(body.data), filter: body.filter ?? null },
        });
        runtime.invalidateCharacterCache();
        return result;
    }

    let avatar = body.avatar ?? body.avatar_url;
    if (avatar !== undefined && avatar !== null) {
        try {
            avatar = assertCharacterAvatarFileName(avatar, hasOwn(body, 'avatar') ? 'avatar' : 'avatar_url');
        } catch (error) {
            throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
        }
    }

    const update = buildCharacterMergeUpdate(avatar == null ? body : { ...body, avatar });
    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar,
        fallbackName: body.name,
    });
    if (!characterId) {
        throw createCharacterIpcError('Character not found', 404);
    }

    await runtime.safeInvoke('merge_character_card_data', {
        name: characterId,
        dto: { update_json: JSON.stringify(update) },
    });
    runtime.invalidateCharacterCache();
    return { ok: true };
}

/**
 * Exports a character card as `'json'` or `'png'`, returning `{ blob, bytes, contentType, fileName }`.
 *
 * @param {{ format?: string | undefined; avatar_url?: unknown; name?: string | undefined }} [params]
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<CharacterExportResult>}
 */
export async function exportCharacterCard(params = {}, deps = {}) {
    const runtime = resolveCharacterRuntime(deps);
    const avatar = params?.avatar_url;
    const format = String(params?.format || 'json').toLowerCase();
    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar,
        fallbackName: params?.name,
    });
    if (!characterId) {
        throw createCharacterIpcError('Character not found', 404);
    }

    /** @type {'json' | 'png' | ''} */
    const normalizedFormat = format === 'json' || format === 'png' ? format : '';
    if (!normalizedFormat) {
        throw createCharacterIpcError('Unsupported export format', 400);
    }

    const exported = await runtime.safeInvoke('export_character_content', {
        dto: { name: characterId, format: normalizedFormat },
    });
    const bytes = normalizeBinaryPayload(exported);
    if (normalizedFormat === 'png' && bytes.byteLength === 0) {
        throw createCharacterIpcError('Character export payload is empty', 500);
    }

    /** @type {'image/png' | 'application/json'} */
    const contentType = normalizedFormat === 'png' ? 'image/png' : 'application/json';
    const fallbackName = `${characterId}.${normalizedFormat}`;
    const rawDownloadName = String(avatar || fallbackName).replace(/\.png$/i, `.${normalizedFormat}`);
    const fileName = sanitizeAttachmentFileName(rawDownloadName, fallbackName);
    const blob = new Blob([new Uint8Array(bytes)], { type: contentType });

    return {
        blob,
        bytes,
        contentType,
        fileName,
    };
}

/**
 * Imports or replaces a character card from multipart `FormData` (supporting both
 * uploaded Blobs and host-staged `staged_path`), ensuring staged cleanup and cache invalidation.
 *
 * @param {FormData} formData
 * @param {CharacterIpcDeps} [deps]
 * @returns {Promise<CharacterImportResult>}
 */
export async function importCharacterFromForm(formData, deps = {}) {
    if (!(formData instanceof FormData)) {
        throw createCharacterIpcError('Expected multipart form data', 400);
    }

    const stagedPath = formData.get('staged_path');
    const file = formData.get('avatar');
    if (stagedPath === null && !(file instanceof Blob)) {
        throw createCharacterIpcError('No character file provided', 400);
    }

    /** @type {string | null} */
    let preserveFileName = null;
    /** @type {string | null} */
    let replacementName = null;
    const requestedPreservedName = formData.get('preserved_name');
    if (requestedPreservedName !== null && String(requestedPreservedName).length > 0) {
        try {
            preserveFileName = assertCharacterAvatarFileName(requestedPreservedName, 'preserved_name', { required: true });
        } catch (error) {
            throw createCharacterIpcError(getCommandErrorMessage(error), 400, error);
        }

        replacementName = preserveFileName.slice(0, -'.png'.length);
    }

    const runtime = resolveCharacterRuntime(deps);
    let fileInfo;
    if (stagedPath !== null) {
        fileInfo = runtime.adoptStagedFile(String(stagedPath));
    } else {
        const fileType = String(formData.get('file_type') || '').trim().toLowerCase();
        const fallbackName = fileType ? `import.${fileType}` : 'import.bin';
        const preferredName = file instanceof File && file.name ? file.name : fallbackName;
        fileInfo = await runtime.materializeUploadFile(/** @type {Blob} */ (file), {
            kind: 'character-import',
            preferredName,
            preferredExtension: fileType,
        });
    }

    let imported;
    let replaced = false;
    try {
        if (replacementName) {
            try {
                imported = await runtime.safeInvoke('replace_character', {
                    dto: { file_path: fileInfo.filePath, name: replacementName },
                });
                replaced = true;
            } catch (error) {
                if (commandErrorStatus(error) !== 404) {
                    throw error;
                }
            }
        }
        if (!imported) {
            imported = await runtime.safeInvoke('import_character', {
                dto: { file_path: fileInfo.filePath, preserve_file_name: preserveFileName },
            });
        }
    } finally {
        await fileInfo.cleanup();
    }

    const normalized = runtime.normalizeCharacter(imported.character);
    runtime.invalidateCharacterCache();
    const fileName = String(normalized?.avatar || '').replace(/\.png$/i, '');

    return {
        file_name: fileName,
        replaced,
        character: normalized,
        lorebook: imported.lorebook,
        post_import: {
            has_agent_profiles: hasCharacterEmbeddedAgentAsset(normalized, 'agentProfiles'),
            has_agent_skills: hasCharacterEmbeddedAgentAsset(normalized, 'skills'),
        },
    };
}
