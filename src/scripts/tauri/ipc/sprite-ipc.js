// @ts-check

import { createUploadService } from '../../../tauri/main/services/uploads/upload-service.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * @typedef {import('../../../tauri/main/context/types.js').MaterializeUploadFileFn} MaterializeUploadFileFn
 * @typedef {{
 *   invoke?: ((command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>) | undefined;
 *   rawInvoke?: ((command: string, args?: any, options?: { headers?: HeadersInit }) => Promise<any>) | undefined;
 *   materializeUploadFile?: MaterializeUploadFileFn | undefined;
 * }} SpriteIpcDeps
 */

/**
 * Stages an uploaded blob via the host upload service, executes `run(filePath)`,
 * and guarantees cleanup even if the native command throws.
 *
 * @template T
 * @param {Blob} file
 * @param {{ kind?: string; preferredName?: string; preferredExtension?: string }} options
 * @param {SpriteIpcDeps} deps
 * @param {(filePath: string) => Promise<T>} run
 * @returns {Promise<T>}
 */
async function withStagedSpriteUpload(file, options, deps, run) {
    const invokeFn = deps.invoke ?? hostInvoke;
    const materializeUploadFile = deps.materializeUploadFile
        ?? createUploadService({
            safeInvoke: /** @type {any} */ (invokeFn),
            invoke: /** @type {any} */ (deps.rawInvoke ?? deps.invoke),
        }).materializeUploadFile;
    const fileInfo = await materializeUploadFile(file, options);
    try {
        return await run(fileInfo.filePath);
    } finally {
        await fileInfo.cleanup();
    }
}

/**
 * Lists expression sprites for a character or sprite folder name.
 *
 * @param {string} name
 * @param {Pick<SpriteIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<Array<{ label: string; path: string }>>}
 */
export async function listSprites(name, deps = {}) {
    const normalizedName = String(name || '');
    if (!normalizedName) {
        throw new Error('Sprite set name is required');
    }
    const invokeFn = deps.invoke ?? hostInvoke;
    return (await invokeFn('list_sprites', { dto: { name: normalizedName } })) || [];
}

/**
 * Stages and uploads a single expression sprite image.
 *
 * @param {{ name: string; label: string; spriteName?: string | undefined; file: Blob }} params
 * @param {SpriteIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function uploadSprite({ name, label, spriteName, file }, deps = {}) {
    const normalizedName = String(name || '');
    const normalizedLabel = String(label || '');
    const resolvedSpriteName = String(spriteName || normalizedLabel);
    if (!(file instanceof Blob) || !normalizedName || !normalizedLabel) {
        throw new Error('Sprite upload requires file, name, and label');
    }

    const invokeFn = deps.invoke ?? hostInvoke;
    const originalFilename = file instanceof File && file.name ? file.name : 'sprite.bin';
    await withStagedSpriteUpload(
        file,
        { kind: 'sprite', preferredName: originalFilename },
        deps,
        filePath => invokeFn('upload_sprite', {
            dto: {
                name: normalizedName,
                sprite_name: resolvedSpriteName,
                original_filename: originalFilename,
                file_path: filePath,
            },
        }),
    );
    return { ok: true };
}

/**
 * Stages and imports a zip pack of expression sprites.
 *
 * @param {{ name: string; file: Blob }} params
 * @param {SpriteIpcDeps} [deps]
 * @returns {Promise<{ ok: true; count: number }>}
 */
export async function uploadSpritePack({ name, file }, deps = {}) {
    const normalizedName = String(name || '');
    if (!(file instanceof Blob) || !normalizedName) {
        throw new Error('Sprite pack upload requires file and name');
    }

    const invokeFn = deps.invoke ?? hostInvoke;
    const originalFilename = file instanceof File && file.name ? file.name : 'sprites.zip';
    const count = await withStagedSpriteUpload(
        file,
        { kind: 'sprite-pack', preferredName: originalFilename, preferredExtension: 'zip' },
        deps,
        filePath => invokeFn('upload_sprite_pack', {
            dto: { name: normalizedName, file_path: filePath },
        }),
    );
    return { ok: true, count: Number(count) || 0 };
}

/**
 * Deletes an expression sprite by character/folder name and spriteName (falling back to label).
 *
 * @param {{ name: string; spriteName?: string | undefined; label?: string | undefined }} params
 * @param {Pick<SpriteIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<void>}
 */
export async function deleteSprite({ name, spriteName, label }, deps = {}) {
    const normalizedName = String(name || '');
    const resolvedSpriteName = String(spriteName || label || '');
    if (!normalizedName || !resolvedSpriteName) {
        throw new Error('Sprite delete requires name and spriteName');
    }
    const invokeFn = deps.invoke ?? hostInvoke;
    await invokeFn('delete_sprite', {
        dto: { name: normalizedName, sprite_name: resolvedSpriteName },
    });
}
