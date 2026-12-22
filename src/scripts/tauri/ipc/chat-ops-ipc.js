// @ts-check

import { getActiveHostContext } from '../../../tauri/main/context/runtime-context.js';
import {
    ensureJsonl,
    exportChatAsText,
    formatFileSize,
    stripJsonl,
} from '../../../tauri/main/kernel/chat-utils.js';
import { characterAvatarFileNameFromStem } from '../../../tauri/main/services/characters/character-identity.js';
import { createCharacterService } from '../../../tauri/main/services/characters/character-service.js';
import { createUploadService } from '../../../tauri/main/services/uploads/upload-service.js';
import {
    commandErrorStatus,
    extractErrorText,
    getCommandErrorMessage,
} from '../../util/command-error-utils.js';
import { payloadToJsonl } from '../chat/jsonl.js';
import {
    loadCharacterChatPayload,
    loadGroupChatPayload,
} from '../chat/transport.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * @typedef {import('../../../tauri/main/context/types.js').TauriMainContext} TauriMainContext
 * @typedef {import('../../../tauri/main/context/types.js').MaterializeUploadFileFn} MaterializeUploadFileFn
 *
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} InvokeFn
 *
 * @typedef {{
 *   context?: Partial<TauriMainContext> | null | undefined;
 *   invoke?: InvokeFn | undefined;
 *   safeInvoke?: ((command: any, args?: any) => Promise<any>) | undefined;
 *   rawInvoke?: ((command: any, args?: any, options?: { headers?: HeadersInit }) => Promise<any>) | undefined;
 *   resolveCharacterId?: ((options?: { avatar?: any; fallbackName?: string }) => Promise<string | null>) | undefined;
 *   materializeUploadFile?: MaterializeUploadFileFn | undefined;
 *   ensureJsonl?: ((fileName: string) => string) | undefined;
 *   stripJsonl?: ((fileName: string) => string) | undefined;
 *   formatFileSize?: ((value: any) => string) | undefined;
 *   exportChatAsText?: ((frontendChat: any) => string) | undefined;
 *   loadCharacterChatPayload?: typeof loadCharacterChatPayload | undefined;
 *   loadGroupChatPayload?: typeof loadGroupChatPayload | undefined;
 * }} ChatOpsIpcDeps
 *
 * @typedef {{
 *   file_name: string;
 *   file_size: string;
 *   message_count: number;
 *   preview_message: string;
 *   last_mes: number;
 * }} ChatSearchResultItem
 *
 * @typedef {{
 *   file_id: string;
 *   file_name: string;
 *   file_size: string;
 *   chat_items: number;
 *   mes: string;
 *   last_mes: number;
 *   chat_metadata?: Record<string, any>;
 * }} GroupChatInfoResult
 *
 * @typedef {{
 *   file_name: string;
 *   file_size: string;
 *   chat_items: number;
 *   mes: string;
 *   last_mes: number;
 *   avatar?: string;
 *   group?: string;
 *   chat_metadata?: Record<string, any>;
 * }} RecentChatEntry
 */

/**
 * @param {string} message
 * @param {number} status
 * @param {{ details?: string | undefined; cause?: unknown }} [extra]
 * @returns {Error & { status: number; details?: string }}
 */
function createChatOpsError(message, status, extra) {
    const error = /** @type {Error & { status: number; details?: string }} */ (
        extra?.cause === undefined ? new Error(message) : new Error(message, { cause: extra.cause })
    );
    error.status = status;
    if (extra?.details !== undefined) {
        error.details = extra.details;
    }
    return error;
}

/**
 * Resolves the active singleton `TauriMainContext` services in production while
 * allowing unit tests to inject custom `deps` without mutating host state.
 *
 * @param {ChatOpsIpcDeps} [deps]
 */
function resolveChatOpsRuntime(deps = {}) {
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

    return {
        safeInvoke,
        resolveCharacterId: deps.resolveCharacterId
            ?? hostContext?.resolveCharacterId
            ?? ((options) => getCharacterService().resolveCharacterId(options)),
        materializeUploadFile: deps.materializeUploadFile
            ?? hostContext?.materializeUploadFile
            ?? ((file, options) => getUploadService().materializeUploadFile(file, options)),
        ensureJsonl: deps.ensureJsonl ?? hostContext?.ensureJsonl ?? ensureJsonl,
        stripJsonl: deps.stripJsonl ?? hostContext?.stripJsonl ?? stripJsonl,
        formatFileSize: deps.formatFileSize ?? hostContext?.formatFileSize ?? formatFileSize,
        exportChatAsText: deps.exportChatAsText ?? hostContext?.exportChatAsText ?? exportChatAsText,
        loadCharacterChatPayload: deps.loadCharacterChatPayload ?? loadCharacterChatPayload,
        loadGroupChatPayload: deps.loadGroupChatPayload ?? loadGroupChatPayload,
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
            throw createChatOpsError(getCommandErrorMessage(error), 400, { cause: error });
        }
        throw error;
    }
}

/**
 * @template T
 * @param {{ materializeUploadFile: MaterializeUploadFileFn }} runtime
 * @param {Blob} file
 * @param {{ kind?: string; preferredName?: string; preferredExtension?: string }} options
 * @param {(filePath: string) => Promise<T>} run
 * @returns {Promise<T>}
 */
async function withMaterializedUpload(runtime, file, options, run) {
    const fileInfo = await runtime.materializeUploadFile(file, options);
    try {
        return await run(fileInfo.filePath);
    } finally {
        await fileInfo.cleanup();
    }
}

/**
 * @param {{ stripJsonl: (fileName: string) => string; formatFileSize: (value: any) => string }} runtime
 * @param {unknown} results
 * @returns {ChatSearchResultItem[]}
 */
function mapChatSummaryResults(runtime, results) {
    return Array.isArray(results)
        ? results.map((entry) => ({
            // SillyTavern's chat search exposes the extensionless file id as file_name.
            file_name: runtime.stripJsonl(String(entry?.file_name ?? '')),
            file_size: runtime.formatFileSize(entry.file_size),
            message_count: Number(entry.message_count || 0),
            preview_message: entry.preview || '',
            last_mes: Number(entry.date || 0),
        }))
        : [];
}

/**
 * @param {unknown} value
 * @returns {Array<{ file_name: string; avatar: string; group: string }>}
 */
function normalizePinnedChats(value) {
    if (!Array.isArray(value)) {
        return [];
    }

    return value
        .filter((entry) => Boolean(entry && typeof entry === 'object'))
        .map((entry) => ({
            file_name: String(entry.file_name || ''),
            avatar: String(entry.avatar || ''),
            group: String(entry.group || ''),
        }))
        .filter((entry) => entry.file_name.length > 0);
}

/**
 * @param {RecentChatEntry} chat
 * @param {Array<{ file_name: string; avatar: string; group: string }>} pinnedChats
 * @returns {boolean}
 */
function isPinnedRecentChat(chat, pinnedChats) {
    return pinnedChats.some((pinned) =>
        pinned.file_name === String(chat?.file_name || '')
        && pinned.avatar === String(chat?.avatar || '')
        && pinned.group === String(chat?.group || ''),
    );
}

/**
 * Deletes a character chat file by exact avatar identity (or fallback character name).
 *
 * @param {{
 *   chatfile?: string | undefined;
 *   file_name?: string | undefined;
 *   file?: string | undefined;
 *   avatar_url?: unknown;
 *   ch_name?: string | undefined;
 *   character_name?: string | undefined;
 * }} [params]
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteCharacterChatFile(params = {}, deps = {}) {
    const runtime = resolveChatOpsRuntime(deps);
    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar: params?.avatar_url,
        fallbackName: params?.ch_name || params?.character_name,
    });
    const fileName = runtime.stripJsonl(params?.chatfile || params?.file_name || params?.file || '');
    if (!characterId || !fileName.trim()) {
        return { ok: true };
    }

    try {
        await runtime.safeInvoke('delete_chat', { characterName: characterId, fileName });
        return { ok: true };
    } catch (error) {
        const details = extractErrorText(error);
        throw createChatOpsError(
            details ? `Failed to delete chat: ${details}` : 'Failed to delete chat',
            500,
            { details, cause: error },
        );
    }
}

/**
 * Renames a character or group chat file and returns `{ ok: true, sanitizedFileName }`.
 *
 * @param {{
 *   is_group?: boolean | undefined;
 *   avatar_url?: unknown;
 *   original_file?: string | undefined;
 *   old_file_name?: string | undefined;
 *   renamed_file?: string | undefined;
 *   new_file_name?: string | undefined;
 * }} [params]
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<{ ok: true; sanitizedFileName: string }>}
 */
export async function renameCharacterChatFile(params = {}, deps = {}) {
    const runtime = resolveChatOpsRuntime(deps);
    const oldFileName = runtime.stripJsonl(params?.original_file || params?.old_file_name || '');
    const newFileName = runtime.stripJsonl(params?.renamed_file || params?.new_file_name || '');
    if (!oldFileName.trim() || !newFileName.trim()) {
        throw createChatOpsError('Invalid rename payload', 400);
    }

    if (params?.is_group) {
        try {
            const sanitizedFileName = await runtime.safeInvoke('rename_group_chat', {
                dto: { old_file_name: oldFileName, new_file_name: newFileName },
            });
            return { ok: true, sanitizedFileName: String(sanitizedFileName ?? '') };
        } catch (error) {
            console.error('Failed to rename group chat:', error);
            const details = extractErrorText(error);
            throw createChatOpsError(details || 'Failed to rename group chat', 400, { details, cause: error });
        }
    }

    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar: params?.avatar_url,
    });
    if (!characterId) {
        throw createChatOpsError('Invalid rename payload', 400);
    }

    try {
        const sanitizedFileName = await runtime.safeInvoke('rename_chat', {
            dto: { character_name: characterId, old_file_name: oldFileName, new_file_name: newFileName },
        });
        return { ok: true, sanitizedFileName: String(sanitizedFileName ?? '') };
    } catch (error) {
        console.error('Failed to rename chat:', error);
        const details = extractErrorText(error);
        throw createChatOpsError(details || 'Failed to rename chat', 400, { details, cause: error });
    }
}

/**
 * Searches or lists character or group chat summaries in the upstream history shape.
 *
 * @param {{
 *   query?: string | undefined;
 *   avatar_url?: unknown;
 *   group_id?: string | null | undefined;
 * }} [payload]
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<ChatSearchResultItem[]>}
 */
export async function searchCharacterChats(payload = {}, deps = {}) {
    const runtime = resolveChatOpsRuntime(deps);
    const query = String(payload?.query || '');
    const hasQuery = query.trim().length > 0;

    if (payload?.group_id) {
        const group = await runtime.safeInvoke('group_handle', {
            request: { action: 'get', id: String(payload.group_id) },
        });
        const chatIds = Array.isArray(group?.chats)
            ? group.chats.map((/** @type {unknown} */ chatId) => String(chatId ?? '')).filter((/** @type {string} */ chatId) => chatId.trim())
            : [];
        if (chatIds.length === 0) {
            return [];
        }

        const results = hasQuery
            ? await runtime.safeInvoke('search_group_chats', { query, chat_ids: chatIds })
            : await runtime.safeInvoke('list_group_chat_summaries', { chat_ids: chatIds, include_metadata: false });
        const mapped = mapChatSummaryResults(runtime, results);
        mapped.sort((a, b) => Number(b.last_mes || 0) - Number(a.last_mes || 0));
        return mapped;
    }

    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar: payload?.avatar_url,
    });
    const results = hasQuery
        ? await runtime.safeInvoke('search_chats', { query, characterFilter: characterId || null })
        : await runtime.safeInvoke('list_chat_summaries', { character_filter: characterId || null, include_metadata: false });
    return mapChatSummaryResults(runtime, results);
}

/**
 * Loads a character or group chat via the side-channel payload transport (never mutating
 * the active editor revision baseline) and formats it as `'txt'` or `'jsonl'`.
 *
 * @param {{
 *   is_group?: boolean | undefined;
 *   format?: string | undefined;
 *   exportfilename?: string | undefined;
 *   file?: string | undefined;
 *   file_name?: string | undefined;
 *   avatar_url?: unknown;
 *   ch_name?: string | undefined;
 * }} [payload]
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<{ message: string; result: string }>}
 */
export async function exportChatPayload(payload = {}, deps = {}) {
    const runtime = resolveChatOpsRuntime(deps);
    const isGroup = Boolean(payload?.is_group);
    const format = String(payload?.format || 'txt').toLowerCase();
    const exportFilename = String(payload?.exportfilename || '');
    const fileName = runtime.stripJsonl(payload?.file || payload?.file_name || '');
    if (!fileName.trim()) {
        throw createChatOpsError('Invalid export payload', 400);
    }

    /** @type {string | null} */
    let characterId = null;
    if (!isGroup) {
        characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
            avatar: payload?.avatar_url,
            fallbackName: payload?.ch_name,
        });
        if (!characterId) {
            throw createChatOpsError('Invalid export payload', 400);
        }
    }

    let loaded;
    try {
        loaded = isGroup
            ? await runtime.loadGroupChatPayload({ id: fileName, allowNotFound: false })
            : await runtime.loadCharacterChatPayload({
                characterName: characterId,
                avatarUrl: payload?.avatar_url,
                fileName,
                allowNotFound: false,
            });
    } catch (error) {
        const details = extractErrorText(error);
        throw createChatOpsError(
            details ? `Failed to export chat: ${details}` : 'Failed to export chat',
            500,
            { details, cause: error },
        );
    }

    const result = format === 'jsonl' ? payloadToJsonl(loaded) : runtime.exportChatAsText(loaded);
    return {
        message: exportFilename ? `Chat saved to ${exportFilename}` : 'Chat exported',
        result,
    };
}

/**
 * Reads summary info (and optional `chat_metadata`) for a single group chat.
 *
 * @param {{ id?: string | undefined; metadata?: boolean | undefined } | string} payload
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<GroupChatInfoResult | null>}
 */
export async function getGroupChatInfo(payload, deps = {}) {
    const runtime = resolveChatOpsRuntime(deps);
    const normalized = typeof payload === 'string' ? { id: payload } : (payload ?? {});
    const id = String(normalized.id ?? '');
    if (!id.trim()) {
        throw createChatOpsError('Invalid group chat id', 400);
    }
    const withMetadata = Boolean(normalized.metadata);

    try {
        const summary = await runtime.safeInvoke('chat_api_handle', {
            request: {
                action: 'get_summary',
                target: { kind: 'group', chatId: runtime.stripJsonl(id) },
                includeMetadata: withMetadata,
            },
        });
        if (!summary || typeof summary !== 'object') {
            return null;
        }

        const fileName = runtime.ensureJsonl(summary.file_name || '');
        const preview = String(summary.preview || '');
        const messageCount = Number(summary.message_count || 0);
        return {
            file_id: runtime.stripJsonl(fileName),
            file_name: fileName,
            file_size: runtime.formatFileSize(summary.file_size),
            chat_items: messageCount,
            mes: preview || (messageCount > 0 ? '' : '[The chat is empty]'),
            last_mes: Number(summary.date || 0),
            ...(withMetadata ? { chat_metadata: summary.chat_metadata || {} } : {}),
        };
    } catch (error) {
        const details = extractErrorText(error);
        throw createChatOpsError(
            details ? `Failed to load group chat info: ${details}` : 'Failed to load group chat info',
            500,
            { details, cause: error },
        );
    }
}

/**
 * Deletes a group chat file by chat id.
 *
 * @param {string | { id?: string | undefined }} idOrPayload
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteGroupChatFile(idOrPayload, deps = {}) {
    const id = String(typeof idOrPayload === 'string' ? idOrPayload : (idOrPayload?.id ?? ''));
    if (!id.trim()) {
        throw createChatOpsError('Invalid group chat id', 400);
    }

    const runtime = resolveChatOpsRuntime(deps);
    try {
        await runtime.safeInvoke('delete_group_chat', { dto: { id } });
        return { ok: true };
    } catch (error) {
        const details = extractErrorText(error);
        throw createChatOpsError(details || 'Failed to delete group chat', 400, { details, cause: error });
    }
}

/**
 * Imports a character chat from multipart `FormData` (preserving the Blob upload &
 * `staged.cleanup()` path even when `backup_name` is also set) or restores from a backup.
 *
 * @param {FormData} formData
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<{ res: true; fileNames: string[] }>}
 */
export async function importCharacterChatFromForm(formData, deps = {}) {
    if (!(formData instanceof FormData)) {
        throw createChatOpsError('Expected multipart form data', 400);
    }

    const backupName = String(formData.get('backup_name') || '').trim();
    const file = formData.get('avatar');
    const restoreFromBackup = Boolean(backupName) && !(file instanceof Blob);
    if (!restoreFromBackup && !(file instanceof Blob)) {
        throw createChatOpsError('No chat file provided', 400);
    }

    const fileType = String(formData.get('file_type') || '').trim().toLowerCase();
    if (!restoreFromBackup && !['json', 'jsonl'].includes(fileType)) {
        throw createChatOpsError('Unsupported chat file type', 400);
    }

    const runtime = resolveChatOpsRuntime(deps);
    const characterDisplayName = String(formData.get('character_name') || '').trim();
    const characterId = await resolveCharacterIdStrict(runtime.resolveCharacterId, {
        avatar: formData.get('avatar_url'),
        fallbackName: characterDisplayName,
    });
    if (!characterId) {
        throw createChatOpsError('Character not found for chat import', 400);
    }

    const fileNames = restoreFromBackup
        ? await runtime.safeInvoke('restore_character_chat_backup', {
            dto: {
                backup_name: backupName,
                character_name: characterId,
                character_display_name: characterDisplayName || characterId,
            },
        })
        : await withMaterializedUpload(
            runtime,
            /** @type {Blob} */ (file),
            {
                kind: 'chat-import',
                preferredName: file instanceof File && file.name ? file.name : `import.${fileType}`,
                preferredExtension: fileType,
            },
            (filePath) => runtime.safeInvoke('import_character_chats', {
                dto: {
                    character_name: characterId,
                    character_display_name: characterDisplayName || null,
                    user_name: String(formData.get('user_name') || '').trim() || null,
                    file_path: filePath,
                    file_type: fileType,
                },
            }),
        );

    return { res: true, fileNames: Array.isArray(fileNames) ? fileNames : [] };
}

/**
 * Imports a group chat from multipart `FormData` (supporting both Blob upload with
 * guaranteed staged cleanup and backup restoration) and returns `{ res: chatId }`.
 *
 * @param {FormData} formData
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<{ res: string }>}
 */
export async function importGroupChatFromForm(formData, deps = {}) {
    if (!(formData instanceof FormData)) {
        throw createChatOpsError('Expected multipart form data', 400);
    }

    const backupName = String(formData.get('backup_name') || '').trim();
    const file = formData.get('avatar');
    const restoreFromBackup = Boolean(backupName) && !(file instanceof Blob);
    if (!restoreFromBackup && !(file instanceof Blob)) {
        throw createChatOpsError('No group chat file provided', 400);
    }

    const runtime = resolveChatOpsRuntime(deps);
    const chatId = restoreFromBackup
        ? await runtime.safeInvoke('restore_group_chat_backup', { dto: { backup_name: backupName } })
        : await withMaterializedUpload(
            runtime,
            /** @type {Blob} */ (file),
            {
                kind: 'chat-import',
                preferredName: file instanceof File && file.name ? file.name : 'group-chat.jsonl',
                preferredExtension: 'jsonl',
            },
            (filePath) => runtime.safeInvoke('import_group_chat_payload', { dto: { file_path: filePath } }),
        );

    return { res: String(chatId || '') };
}

/**
 * Lists recent character and group chats, keeping pinned chats first and enforcing
 * the requested display limit plus pinned entries.
 *
 * @param {{
 *   max?: number | string | undefined;
 *   pinned?: Array<{ file_name?: string; avatar?: string; group?: string }> | undefined;
 *   metadata?: boolean | undefined;
 * }} [payload]
 * @param {ChatOpsIpcDeps} [deps]
 * @returns {Promise<RecentChatEntry[]>}
 */
export async function getRecentChats(payload = {}, deps = {}) {
    const runtime = resolveChatOpsRuntime(deps);
    try {
        const pinnedChats = normalizePinnedChats(payload?.pinned);
        const requestedMax = Number.parseInt(String(payload?.max ?? ''), 10);
        const requestedRecentLimit = (
            Number.isFinite(requestedMax)
                ? Math.max(0, requestedMax)
                : Number.MAX_SAFE_INTEGER
        );
        const responseLimit = requestedRecentLimit + pinnedChats.length;
        const withMetadata = Boolean(payload?.metadata);
        const groups = await runtime.safeInvoke('group_handle', { request: { action: 'get_all' } });

        /** @type {Map<string, string>} */
        const groupChatToGroup = new Map();
        if (Array.isArray(groups)) {
            groups.forEach((group) => {
                const groupId = String(group?.id || '').trim();
                const chatIds = Array.isArray(group?.chats) ? group.chats : [];
                if (!groupId) {
                    return;
                }

                chatIds.forEach((/** @type {unknown} */ chatId) => {
                    const id = runtime.stripJsonl(String(chatId ?? ''));
                    if (!id.trim() || groupChatToGroup.has(id)) {
                        return;
                    }
                    groupChatToGroup.set(id, groupId);
                });
            });
        }

        /** @type {Array<{ character_name: string; file_name: string }>} */
        const pinnedCharacterRefs = [];
        /** @type {Set<string>} */
        const pinnedCharacterRefKeys = new Set();
        await Promise.all(pinnedChats.map(async (chat) => {
            const avatar = String(chat?.avatar ?? '');
            const fileStem = runtime.stripJsonl(chat?.file_name || '');
            if (!avatar || !fileStem.trim() || chat?.group) {
                return;
            }

            const characterId = await runtime.resolveCharacterId({ avatar });
            if (!characterId) {
                return;
            }

            const key = `${characterId}/${fileStem}`;
            if (pinnedCharacterRefKeys.has(key)) {
                return;
            }
            pinnedCharacterRefKeys.add(key);
            pinnedCharacterRefs.push({
                character_name: characterId,
                file_name: fileStem,
            });
        }));

        /** @type {Array<{ chat_id: string }>} */
        const pinnedGroupRefs = [];
        /** @type {Set<string>} */
        const pinnedGroupRefKeys = new Set();
        pinnedChats.forEach((chat) => {
            const groupId = String(chat?.group || '').trim();
            const fileStem = runtime.stripJsonl(chat?.file_name || '');
            if (!groupId || !fileStem.trim()) {
                return;
            }

            if (groupChatToGroup.get(fileStem) !== groupId) {
                return;
            }

            if (pinnedGroupRefKeys.has(fileStem)) {
                return;
            }
            pinnedGroupRefKeys.add(fileStem);
            pinnedGroupRefs.push({ chat_id: fileStem });
        });

        const characterQueryLimit = requestedRecentLimit + pinnedCharacterRefs.length;
        const groupChatIds = Array.from(groupChatToGroup.keys());
        const groupQueryLimit = requestedRecentLimit + pinnedGroupRefs.length;
        const [characterSummaries, groupSummaries] = await Promise.all([
            runtime.safeInvoke('list_recent_chat_summaries', {
                include_metadata: withMetadata,
                max_entries: characterQueryLimit,
                pinned: pinnedCharacterRefs,
            }),
            groupChatIds.length > 0
                ? runtime.safeInvoke('list_recent_group_chat_summaries', {
                    chat_ids: groupChatIds,
                    include_metadata: withMetadata,
                    max_entries: groupQueryLimit,
                    pinned: pinnedGroupRefs,
                })
                : Promise.resolve([]),
        ]);

        /** @type {RecentChatEntry[]} */
        const characterEntries = [];
        if (Array.isArray(characterSummaries)) {
            for (const chat of characterSummaries) {
                const characterId = String(chat?.character_name ?? '');
                const fileStem = runtime.stripJsonl(chat?.file_name || '');
                if (!characterId || !fileStem.trim()) {
                    continue;
                }

                /** @type {RecentChatEntry} */
                const entry = {
                    file_name: runtime.ensureJsonl(chat.file_name || ''),
                    file_size: runtime.formatFileSize(chat.file_size),
                    chat_items: Number(chat.message_count || 0),
                    mes: String(chat.preview || ''),
                    last_mes: Number(chat.date || 0),
                    avatar: characterAvatarFileNameFromStem(characterId),
                };

                if (withMetadata) {
                    entry.chat_metadata = chat?.chat_metadata || {};
                }

                characterEntries.push(entry);
            }
        }

        /** @type {RecentChatEntry[]} */
        const groupEntries = [];
        if (Array.isArray(groupSummaries)) {
            for (const chat of groupSummaries) {
                const fileName = runtime.ensureJsonl(chat.file_name || '');
                const fileStem = runtime.stripJsonl(fileName);
                const groupId = groupChatToGroup.get(fileStem);
                if (!groupId) {
                    continue;
                }

                /** @type {RecentChatEntry} */
                const entry = {
                    file_name: fileName,
                    file_size: runtime.formatFileSize(chat.file_size),
                    chat_items: Number(chat.message_count || 0),
                    mes: String(chat.preview || ''),
                    last_mes: Number(chat.date || 0),
                    group: groupId,
                };

                if (withMetadata) {
                    entry.chat_metadata = chat?.chat_metadata || {};
                }

                groupEntries.push(entry);
            }
        }

        const allEntries = [...characterEntries, ...groupEntries];
        allEntries.sort((a, b) => {
            const aPinned = isPinnedRecentChat(a, pinnedChats);
            const bPinned = isPinnedRecentChat(b, pinnedChats);
            if (aPinned && !bPinned) {
                return -1;
            }
            if (!aPinned && bPinned) {
                return 1;
            }

            return Number(b.last_mes || 0) - Number(a.last_mes || 0);
        });

        return allEntries.slice(0, Math.max(0, responseLimit));
    } catch (error) {
        const details = extractErrorText(error);
        throw createChatOpsError(
            details ? `Failed to load recent chats: ${details}` : 'Failed to load recent chats',
            500,
            { details, cause: error },
        );
    }
}
