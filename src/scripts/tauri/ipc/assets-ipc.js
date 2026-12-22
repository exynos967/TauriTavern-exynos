// @ts-check

import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { createByteStreamService } from '../../../tauri/main/services/files/byte-stream-service.js';
import { expectCharacter, stageUrlContent, takeUrlContent } from '../../../tauri/main/services/files/url-content.js';
import { createUploadService } from '../../../tauri/main/services/uploads/upload-service.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * @typedef {import('../../../tauri/main/context/types.js').AdoptStagedFileFn} AdoptStagedFileFn
 * @typedef {{
 *   invoke?: ((command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>) | undefined;
 *   adoptStagedFile?: AdoptStagedFileFn | undefined;
 *   createByteStream?: ((rid: number) => ReadableStream<Uint8Array>) | undefined;
 * }} AssetsIpcDeps
 */

/**
 * Returns the installed asset library grouped by asset category.
 *
 * @param {Pick<AssetsIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function getAssetsLibrary(deps = {}) {
    const invokeFn = deps.invoke ?? hostInvoke;
    return (await invokeFn('get_assets_library')) || {};
}

/**
 * Deletes an installed asset from the specified category.
 *
 * @param {{ category?: string | undefined; filename?: string | undefined }} [params]
 * @param {Pick<AssetsIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<void>}
 */
export async function deleteAsset({ category = '', filename = '' } = {}, deps = {}) {
    const invokeFn = deps.invoke ?? hostInvoke;
    await invokeFn('delete_asset', {
        category: String(category || ''),
        filename: String(filename || ''),
    });
}

/**
 * Lists character-scoped assets for a given character name and category.
 *
 * @param {{ name?: string | undefined; category?: string | undefined }} [params]
 * @param {Pick<AssetsIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<any[]>}
 */
export async function getCharacterAssets({ name = '', category = '' } = {}, deps = {}) {
    const invokeFn = deps.invoke ?? hostInvoke;
    return (await invokeFn('get_character_assets', {
        name: String(name || ''),
        category: String(category || ''),
    })) || [];
}

/**
 * Downloads an asset from a remote URL.
 * - For `category === 'character'`, stages the remote card via `stage_content_from_url`,
 *   streams its bytes via `open_staged_file`, cleans up the staged file, and returns `{ bytes, type }`.
 * - For stored asset categories (`ambient`, `bgm`, `blip`, etc.), invokes `download_asset`
 *   with the active locale and resolves to `{ ok: true }`.
 *
 * @param {{ url?: string | undefined; category?: string | undefined; filename?: string | undefined }} [params]
 * @param {AssetsIpcDeps} [deps]
 * @returns {Promise<{ bytes: ArrayBuffer; type: string } | { ok: true }>}
 */
export async function downloadAsset({ url = '', category = '', filename = '' } = {}, deps = {}) {
    const invokeFn = deps.invoke ?? hostInvoke;
    const normalizedUrl = String(url || '');
    const normalizedCategory = String(category || '');

    if (normalizedCategory === 'character') {
        const safeInvoke = /** @type {any} */ (invokeFn);
        const card = expectCharacter(await stageUrlContent(safeInvoke, normalizedUrl));
        const adoptStagedFile = deps.adoptStagedFile
            ?? createUploadService({ safeInvoke }).adoptStagedFile;
        const createByteStream = deps.createByteStream
            ?? createByteStreamService({ invoke: invokeFn }).createByteStream;
        return takeUrlContent({ safeInvoke, adoptStagedFile, createByteStream }, card);
    }

    await invokeFn('download_asset', {
        url: normalizedUrl,
        category: normalizedCategory,
        filename: String(filename || ''),
        locale: getSillyTavernLocale(),
    });
    return { ok: true };
}
