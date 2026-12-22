// @ts-check

import { getActiveHostContext } from '../../../tauri/main/context/runtime-context.js';
import { parseCropParam } from '../../../tauri/main/services/characters/character-request-utils.js';
import { createUploadService } from '../../../tauri/main/services/uploads/upload-service.js';
import { commandErrorStatus, getCommandErrorMessage } from '../../util/command-error-utils.js';
import { hostInvalidateAll, hostInvoke } from '../host-invoke.js';

/**
 * @typedef {import('../../../tauri/main/context/types.js').TauriMainContext} TauriMainContext
 * @typedef {import('../../../tauri/main/context/types.js').MaterializeUploadFileFn} MaterializeUploadFileFn
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} ResourceInvokeFn
 * @typedef {{
 *   invoke?: ResourceInvokeFn | undefined;
 *   rawInvoke?: ((command: string, args?: any, options?: { headers?: HeadersInit }) => Promise<any>) | undefined;
 *   invalidateAll?: ((command: string) => void) | undefined;
 *   materializeUploadFile?: MaterializeUploadFileFn | undefined;
 *   uploadAvatarFromForm?: ((formData: FormData, requestUrl: URL) => Promise<any>) | undefined;
 *   context?: Partial<TauriMainContext> | null | undefined;
 * }} ResourceIpcDeps
 * @typedef {{
 *   name: string;
 *   data: string;
 * }} UploadUserFileParams
 * @typedef {{
 *   image: string;
 *   format?: string | undefined;
 *   filename?: string | undefined;
 *   ch_name?: string | undefined;
 *   chName?: string | undefined;
 * }} UploadUserImageParams
 * @typedef {{
 *   folder: string;
 *   type?: number | undefined;
 *   sortField?: string | undefined;
 *   sortOrder?: string | undefined;
 * }} ListUserImagesParams
 * @typedef {{
 *   crop?: Record<string, any> | string | null | undefined;
 * }} UploadAvatarOptions
 * @typedef {{
 *   oldBg?: string | undefined;
 *   newBg?: string | undefined;
 *   old_bg?: string | undefined;
 *   new_bg?: string | undefined;
 * }} RenameBackgroundParams
 * @typedef {{
 *   id: string;
 *   name?: string | undefined;
 *   thumbnailFile?: string | undefined;
 *   thumbnail_file?: string | undefined;
 * }} UpdateImageFolderParams
 * @typedef {{
 *   id: string;
 *   thumbnailFile?: string | undefined;
 *   thumbnail_file?: string | undefined;
 * }} ImageFolderThumbnailUpdate
 * @typedef {{
 *   id: string;
 *   paths: string[];
 * }} ImageFolderAssignmentParams
 */

/**
 * @param {string} message
 * @param {number} status
 * @param {unknown} [cause]
 * @returns {Error & { status: number }}
 */
function createResourceError(message, status, cause) {
    const error = /** @type {Error & { status: number }} */ (
        cause === undefined ? new Error(message) : new Error(message, { cause })
    );
    error.status = status;
    return error;
}

/**
 * @param {unknown} value
 * @param {string} key
 * @returns {boolean}
 */
function hasOwn(value, key) {
    return Boolean(
        value
        && typeof value === 'object'
        && !Array.isArray(value)
        && Object.prototype.hasOwnProperty.call(value, key),
    );
}

/**
 * @param {ResourceIpcDeps} [deps]
 * @returns {Partial<TauriMainContext> | null}
 */
function resolveContext(deps) {
    return deps?.context !== undefined ? deps.context : getActiveHostContext();
}

/**
 * @param {ResourceIpcDeps} [deps]
 * @returns {ResourceInvokeFn}
 */
function resolveInvoke(deps) {
    if (deps?.invoke) {
        return deps.invoke;
    }
    const ctx = resolveContext(deps);
    if (typeof ctx?.safeInvoke === 'function') {
        const safeInvoke = ctx.safeInvoke;
        return (command, args) => safeInvoke(/** @type {any} */ (command), args);
    }
    return hostInvoke;
}

/**
 * @param {ResourceIpcDeps} [deps]
 * @returns {(command: string) => void}
 */
function resolveInvalidateAll(deps) {
    if (deps?.invalidateAll) {
        return deps.invalidateAll;
    }
    const ctx = resolveContext(deps);
    if (typeof ctx?.invalidateInvokeAll === 'function') {
        const invalidateInvokeAll = ctx.invalidateInvokeAll;
        return (command) => invalidateInvokeAll(/** @type {any} */ (command));
    }
    return hostInvalidateAll;
}

/**
 * @param {ResourceIpcDeps} [deps]
 */
function invalidateSettings(deps) {
    resolveInvalidateAll(deps)('get_sillytavern_settings');
}

/**
 * @param {ResourceIpcDeps} [deps]
 * @returns {MaterializeUploadFileFn}
 */
function resolveMaterializeUploadFile(deps) {
    if (deps?.materializeUploadFile) {
        return deps.materializeUploadFile;
    }
    const ctx = resolveContext(deps);
    if (!deps?.invoke && typeof ctx?.materializeUploadFile === 'function') {
        return ctx.materializeUploadFile;
    }
    const invokeFn = resolveInvoke(deps);
    return createUploadService({
        safeInvoke: /** @type {any} */ (invokeFn),
        invoke: /** @type {any} */ (deps?.rawInvoke ?? deps?.invoke),
    }).materializeUploadFile;
}

/**
 * Stages an uploaded blob via the host upload service and guarantees cleanup.
 *
 * @template T
 * @param {Blob} file
 * @param {{ kind?: string; preferredName?: string; preferredExtension?: string }} options
 * @param {ResourceIpcDeps} deps
 * @param {(filePath: string) => Promise<T>} run
 * @returns {Promise<T>}
 */
async function withMaterializedUpload(file, options, deps, run) {
    const materializeUploadFile = resolveMaterializeUploadFile(deps);
    const fileInfo = await materializeUploadFile(file, options);
    try {
        return await run(fileInfo.filePath);
    } finally {
        await fileInfo.cleanup();
    }
}

/**
 * @param {unknown} error
 * @param {string} fallback
 * @returns {Error & { status: number }}
 */
function mapBadRequestOrInternalError(error, fallback) {
    if (commandErrorStatus(error) === 400) {
        return createResourceError(getCommandErrorMessage(error) || fallback, 400, error);
    }
    return createResourceError(fallback, 500, error);
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/**
 * Sanitizes a user filename via `user_file_handle` (`sanitize_filename`).
 *
 * @param {string} fileName
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<string>}
 */
export async function sanitizeFileName(fileName, deps = {}) {
    const normalized = String(fileName ?? '');
    if (!normalized) {
        throw createResourceError('No fileName specified', 400);
    }
    const sanitized = await resolveInvoke(deps)('user_file_handle', {
        request: { action: 'sanitize_filename', fileName: normalized },
    });
    return String(sanitized ?? '');
}

/**
 * Uploads a base64-encoded user file attachment via `user_file_handle` (`upload`).
 *
 * @param {UploadUserFileParams} params
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function uploadUserFile(params, deps = {}) {
    const name = String(params?.name || '').trim();
    const data = String(params?.data || '').trim();
    if (!name) {
        throw createResourceError('No upload name specified', 400);
    }
    if (!data) {
        throw createResourceError('No upload data specified', 400);
    }
    const uploaded = await resolveInvoke(deps)('user_file_handle', {
        request: { action: 'upload', name, dataBase64: data },
    });
    return uploaded || {};
}

/**
 * Deletes a user file attachment via `user_file_handle` (`delete`).
 *
 * @param {string} path
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteUserFile(path, deps = {}) {
    const normalizedPath = String(path || '').trim();
    if (!normalizedPath) {
        throw createResourceError('No path specified', 400);
    }
    try {
        await resolveInvoke(deps)('user_file_handle', {
            request: { action: 'delete', path: normalizedPath },
        });
        return { ok: true };
    } catch (error) {
        if (commandErrorStatus(error) === 404) {
            throw createResourceError('File not found', 404, error);
        }
        throw error;
    }
}

/**
 * Verifies existence of user file URLs via `user_file_handle` (`verify`).
 *
 * @param {string[]} urls
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, boolean>>}
 */
export async function verifyUserFile(urls, deps = {}) {
    if (!Array.isArray(urls)) {
        throw createResourceError('No URLs specified', 400);
    }
    const normalizedUrls = urls.map(url => String(url || '').trim()).filter(Boolean);
    const verified = await resolveInvoke(deps)('user_file_handle', {
        request: { action: 'verify', urls: normalizedUrls },
    });
    return verified && typeof verified === 'object' && !Array.isArray(verified) ? verified : {};
}

// ---------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------

/**
 * Uploads a base64-encoded user image via `user_image_handle` (`upload`).
 *
 * @param {UploadUserImageParams} payload
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function uploadUserImage(payload, deps = {}) {
    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
        throw createResourceError('No data provided', 400);
    }
    const image = typeof payload.image === 'string' ? payload.image.trim() : '';
    if (!image) {
        throw createResourceError('No image data provided', 400);
    }
    try {
        const uploaded = await resolveInvoke(deps)('user_image_handle', {
            request: {
                action: 'upload',
                imageBase64: image,
                format: payload.format,
                filename: payload.filename,
                chName: payload.ch_name ?? payload.chName,
            },
        });
        return uploaded || {};
    } catch (error) {
        throw mapBadRequestOrInternalError(error, 'Failed to save the image');
    }
}

/**
 * Lists user images in a folder via `user_image_handle` (`list`).
 *
 * @param {ListUserImagesParams} params
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<string[]>}
 */
export async function listUserImages(params, deps = {}) {
    const folder = String(params?.folder ?? '');
    if (!folder || folder.trim() === '') {
        throw createResourceError('No folder specified', 400);
    }
    try {
        const images = await resolveInvoke(deps)('user_image_handle', {
            request: {
                action: 'list',
                folder,
                mediaType: params?.type,
                sortField: params?.sortField,
                sortOrder: params?.sortOrder,
            },
        });
        return Array.isArray(images) ? images : [];
    } catch (error) {
        throw mapBadRequestOrInternalError(error, 'Unable to retrieve files');
    }
}

/**
 * Lists user image gallery folders via `user_image_handle` (`list_folders`).
 *
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<string[]>}
 */
export async function listUserImageFolders(deps = {}) {
    try {
        const folders = await resolveInvoke(deps)('user_image_handle', {
            request: { action: 'list_folders' },
        });
        return Array.isArray(folders) ? folders : [];
    } catch (error) {
        throw mapBadRequestOrInternalError(error, 'Unable to retrieve folders');
    }
}

/**
 * Deletes a user image via `user_image_handle` (`delete`).
 *
 * @param {string} path
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteUserImage(path, deps = {}) {
    const normalizedPath = String(path || '').trim();
    if (!normalizedPath) {
        throw createResourceError('No path specified', 400);
    }
    try {
        await resolveInvoke(deps)('user_image_handle', {
            request: { action: 'delete', path: normalizedPath },
        });
        return { ok: true };
    } catch (error) {
        const status = commandErrorStatus(error);
        if (status === 404) {
            throw createResourceError('File not found', 404, error);
        }
        if (status === 400) {
            throw createResourceError(getCommandErrorMessage(error) || 'Invalid path', 400, error);
        }
        throw createResourceError('Internal Server Error', 500, error);
    }
}

// ---------------------------------------------------------------------------
// Avatars
// ---------------------------------------------------------------------------

/**
 * Uploads a user/persona avatar using the staged host upload pipeline and
 * invalidates the cached settings snapshot (`get_sillytavern_settings`).
 *
 * @param {FormData} formData
 * @param {UploadAvatarOptions} [options]
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function uploadAvatar(formData, options = {}, deps = {}) {
    if (!(formData instanceof FormData)) {
        throw createResourceError('Expected multipart form data', 400);
    }

    const requestUrl = new URL('http://localhost/api/avatars/upload');
    if (options?.crop !== undefined && options?.crop !== null) {
        requestUrl.searchParams.set(
            'crop',
            typeof options.crop === 'string' ? options.crop : JSON.stringify(options.crop),
        );
    }

    const ctx = resolveContext(deps);
    const uploadFromForm = deps.uploadAvatarFromForm
        ?? (!deps.invoke && !deps.materializeUploadFile && typeof ctx?.uploadAvatarFromForm === 'function'
            ? ctx.uploadAvatarFromForm
            : null);

    let uploaded;
    if (uploadFromForm) {
        uploaded = await uploadFromForm(formData, requestUrl);
    } else {
        const file = formData.get('avatar');
        if (!(file instanceof Blob)) {
            throw createResourceError('Bad request: no avatar file provided', 400);
        }
        const overwriteNameRaw = formData.get('overwrite_name');
        const overwriteName = overwriteNameRaw ? String(overwriteNameRaw) : null;
        const crop = parseCropParam(requestUrl);
        const preferredName = file instanceof File ? file.name : '';
        const invokeFn = resolveInvoke(deps);

        uploaded = await withMaterializedUpload(
            file,
            { kind: 'user-avatar', preferredName },
            deps,
            filePath => invokeFn('upload_avatar', {
                file_path: filePath,
                overwrite_name: overwriteName,
                crop: crop || null,
            }),
        );
    }

    invalidateSettings(deps);
    return uploaded || {};
}

/**
 * Deletes a user/persona avatar via `delete_avatar` and invalidates the
 * cached settings snapshot (`get_sillytavern_settings`).
 *
 * @param {string} avatar
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ result: 'ok' }>}
 */
export async function deleteAvatar(avatar, deps = {}) {
    await resolveInvoke(deps)('delete_avatar', {
        avatar: String(avatar || ''),
    });
    invalidateSettings(deps);
    return { result: 'ok' };
}

// ---------------------------------------------------------------------------
// Backgrounds
// ---------------------------------------------------------------------------

/**
 * Lists all system backgrounds with thumbnail config via `get_all_backgrounds`.
 *
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ images: any[]; config: { width: number; height: number } }>}
 */
export async function listBackgrounds(deps = {}) {
    const images = await resolveInvoke(deps)('get_all_backgrounds');
    if (!Array.isArray(images)) {
        throw new Error('get_all_backgrounds returned non-array payload');
    }
    return {
        images,
        config: { width: 160, height: 90 },
    };
}

/**
 * Lists background folders and image-to-folder assignments via `image_metadata_handle`.
 *
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ folders: any[]; imageFolderMap: Record<string, string[]> }>}
 */
export async function listBackgroundFolders(deps = {}) {
    return resolveInvoke(deps)('image_metadata_handle', {
        request: { action: 'get_background_folders' },
    });
}

/**
 * Stages and uploads a system background via `upload_background_from_path`,
 * leaving filename sanitization to the Rust storage boundary and guaranteeing cleanup.
 *
 * @param {FormData | Blob} input
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<string>}
 */
export async function uploadBackground(input, deps = {}) {
    /** @type {Blob} */
    let file;
    if (input instanceof FormData) {
        const entry = input.get('avatar');
        if (!(entry instanceof Blob)) {
            throw createResourceError('No background file provided', 400);
        }
        file = entry;
    } else if (input instanceof Blob) {
        file = input;
    } else {
        throw createResourceError('Expected multipart form data', 400);
    }

    const rawFilename = file instanceof File ? file.name : 'background.png';
    const invokeFn = resolveInvoke(deps);
    const uploaded = await withMaterializedUpload(
        file,
        { kind: 'background', preferredName: rawFilename },
        deps,
        filePath => invokeFn('upload_background_from_path', {
            filename: rawFilename,
            file_path: filePath,
        }),
    );
    return String(uploaded || rawFilename);
}

/**
 * Deletes a system background via `delete_background`.
 *
 * @param {string} bg
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteBackground(bg, deps = {}) {
    await resolveInvoke(deps)('delete_background', {
        dto: { bg: String(bg || '') },
    });
    return { ok: true };
}

/**
 * Renames a system background via `rename_background`.
 *
 * @param {RenameBackgroundParams} params
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function renameBackground(params, deps = {}) {
    const oldBg = String(params?.oldBg ?? params?.old_bg ?? '');
    const newBg = String(params?.newBg ?? params?.new_bg ?? '');
    await resolveInvoke(deps)('rename_background', {
        dto: { old_bg: oldBg, new_bg: newBg },
    });
    return { ok: true };
}

// ---------------------------------------------------------------------------
// Image Metadata
// ---------------------------------------------------------------------------

/**
 * Retrieves background/image metadata entries matching an optional prefix.
 *
 * @param {string} [prefix='']
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function getAllImageMetadata(prefix = '', deps = {}) {
    return resolveInvoke(deps)('get_all_background_metadata', {
        prefix: typeof prefix === 'string' ? prefix : '',
    });
}

/**
 * Creates a new image metadata folder via `image_metadata_handle` (`create_folder`).
 *
 * @param {string} name
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function createImageFolder(name, deps = {}) {
    return resolveInvoke(deps)('image_metadata_handle', {
        request: { action: 'create_folder', dto: { name: String(name || '') } },
    });
}

/**
 * Updates an image metadata folder's name and/or thumbnail file via `image_metadata_handle` (`update_folder`).
 *
 * @param {UpdateImageFolderParams} params
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function updateImageFolder(params, deps = {}) {
    /** @type {Record<string, any>} */
    const dto = { id: String(params?.id || '') };
    if (hasOwn(params, 'name') && params.name !== undefined) {
        dto.name = params.name;
    }
    if (hasOwn(params, 'thumbnailFile') && params.thumbnailFile !== undefined) {
        dto.thumbnail_file = params.thumbnailFile;
    } else if (hasOwn(params, 'thumbnail_file') && params.thumbnail_file !== undefined) {
        dto.thumbnail_file = params.thumbnail_file;
    }
    return resolveInvoke(deps)('image_metadata_handle', {
        request: { action: 'update_folder', dto },
    });
}

/**
 * Deletes an image metadata folder via `image_metadata_handle` (`delete_folder`).
 *
 * @param {string} id
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteImageFolder(id, deps = {}) {
    await resolveInvoke(deps)('image_metadata_handle', {
        request: { action: 'delete_folder', dto: { id: String(id || '') } },
    });
    return { ok: true };
}

/**
 * Batch-updates folder thumbnail files via `image_metadata_handle` (`set_folder_thumbnails`).
 *
 * @param {ImageFolderThumbnailUpdate[]} updates
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function setImageFolderThumbnails(updates, deps = {}) {
    if (!Array.isArray(updates)) {
        throw createResourceError('"updates" must be an array of {id, thumbnailFile}.', 400);
    }
    /** @type {Array<{ id: string; thumbnail_file: string }>} */
    const dtoUpdates = [];
    for (const update of updates) {
        const thumbnailFile = hasOwn(update, 'thumbnailFile') ? update.thumbnailFile : update?.thumbnail_file;
        if (!update?.id || typeof thumbnailFile !== 'string') {
            throw createResourceError('"updates" must be an array of {id, thumbnailFile}.', 400);
        }
        dtoUpdates.push({ id: update.id, thumbnail_file: thumbnailFile });
    }
    await resolveInvoke(deps)('image_metadata_handle', {
        request: { action: 'set_folder_thumbnails', dto: { updates: dtoUpdates } },
    });
    return { ok: true };
}

/**
 * @param {'assign_images' | 'unassign_images'} action
 * @param {ImageFolderAssignmentParams} params
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
async function mutateImageFolderPaths(action, params, deps = {}) {
    if (!Array.isArray(params?.paths)) {
        throw createResourceError('"paths" array is required.', 400);
    }
    await resolveInvoke(deps)('image_metadata_handle', {
        request: { action, dto: { id: String(params?.id || ''), paths: params.paths } },
    });
    return { ok: true };
}

/**
 * Assigns image paths to a folder via `image_metadata_handle` (`assign_images`).
 *
 * @param {ImageFolderAssignmentParams} params
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export function assignImageToFolder(params, deps = {}) {
    return mutateImageFolderPaths('assign_images', params, deps);
}

/**
 * Unassigns image paths from a folder via `image_metadata_handle` (`unassign_images`).
 *
 * @param {ImageFolderAssignmentParams} params
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export function unassignImageFromFolder(params, deps = {}) {
    return mutateImageFolderPaths('unassign_images', params, deps);
}

// ---------------------------------------------------------------------------
// Themes
// ---------------------------------------------------------------------------

/**
 * Saves a theme preset via `save_theme` and invalidates the cached settings snapshot.
 *
 * @param {Record<string, any> | null | undefined} theme
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function saveTheme(theme, deps = {}) {
    await resolveInvoke(deps)('save_theme', {
        json: JSON.stringify(theme ?? null),
    });
    invalidateSettings(deps);
    return { ok: true };
}

/**
 * Deletes a theme preset by name via `delete_theme` and invalidates the cached settings snapshot.
 *
 * @param {string} name
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteTheme(name, deps = {}) {
    await resolveInvoke(deps)('delete_theme', {
        dto: { name: String(name || '') },
    });
    invalidateSettings(deps);
    return { ok: true };
}

// ---------------------------------------------------------------------------
// Groups
// ---------------------------------------------------------------------------

/**
 * Retrieves all groups via `group_handle` (`get_all`).
 *
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Array<Record<string, any>>>}
 */
export async function getAllGroups(deps = {}) {
    const groups = await resolveInvoke(deps)('group_handle', {
        request: { action: 'get_all' },
    });
    return Array.isArray(groups) ? groups : [];
}

/**
 * Creates a group via `group_handle` (`create`).
 *
 * @param {Record<string, any>} dto
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function createGroup(dto, deps = {}) {
    const created = await resolveInvoke(deps)('group_handle', {
        request: { action: 'create', dto: dto || {} },
    });
    return created || {};
}

/**
 * Updates an existing group via `group_handle` (`update`).
 *
 * @param {Record<string, any>} dto
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function editGroup(dto, deps = {}) {
    const updated = await resolveInvoke(deps)('group_handle', {
        request: { action: 'update', dto: dto || {} },
    });
    return updated || {};
}

/**
 * Deletes a group by ID via `group_handle` (`delete`).
 *
 * @param {string} id
 * @param {ResourceIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteGroup(id, deps = {}) {
    await resolveInvoke(deps)('group_handle', {
        request: { action: 'delete', dto: { id: String(id || '') } },
    });
    return { ok: true };
}
