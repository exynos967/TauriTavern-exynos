// @ts-check

import { createUploadService } from '../../../tauri/main/services/uploads/upload-service.js';
import { hostInvalidateAll, hostInvoke } from '../host-invoke.js';

/**
 * @typedef {import('../../../tauri/main/context/types.js').MaterializeUploadFileFn} MaterializeUploadFileFn
 * @typedef {{
 *   invoke?: ((command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>) | undefined;
 *   rawInvoke?: ((command: string, args?: any, options?: { headers?: HeadersInit }) => Promise<any>) | undefined;
 *   invalidateAll?: ((command: string) => void) | undefined;
 *   materializeUploadFile?: MaterializeUploadFileFn | undefined;
 * }} WorldInfoImportIpcDeps
 */

/**
 * Normalizes/sanitizes a world info file or book name via `normalize_world_info_name`.
 *
 * @param {string} name
 * @param {{ importFilename?: boolean | undefined }} [options]
 * @param {Pick<WorldInfoImportIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function normalizeWorldInfoName(name, { importFilename = false } = {}, deps = {}) {
    const normalizedName = typeof name === 'string' ? name : '';
    if (normalizedName === '') {
        throw new Error('World file must have a name');
    }
    const invokeFn = deps.invoke ?? hostInvoke;
    const result = await invokeFn('normalize_world_info_name', {
        dto: { name: normalizedName, import_filename: Boolean(importFilename) },
    });
    return result || {};
}

/**
 * Imports a world info file via `import_world_info`, passing pre-converted JSON directly
 * when provided or staging the uploaded blob via the host upload service otherwise,
 * and invalidating the cached settings snapshot (`get_sillytavern_settings`).
 *
 * @param {{ file: Blob; convertedData?: string | null | undefined }} params
 * @param {WorldInfoImportIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function importWorldInfoFile({ file, convertedData = null }, deps = {}) {
    if (!(file instanceof Blob)) {
        throw new Error('No world info file provided');
    }

    const invokeFn = deps.invoke ?? hostInvoke;
    const invalidateAll = deps.invalidateAll ?? hostInvalidateAll;
    const normalizedConvertedData = convertedData == null ? null : String(convertedData);
    const originalFilename = file instanceof File && file.name ? file.name : 'world-info.json';

    let result;
    if (normalizedConvertedData && normalizedConvertedData.trim().length > 0) {
        result = await invokeFn('import_world_info', {
            dto: {
                file_path: '',
                original_filename: originalFilename,
                converted_data: normalizedConvertedData,
            },
        });
    } else {
        const materializeUploadFile = deps.materializeUploadFile
            ?? createUploadService({
                safeInvoke: /** @type {any} */ (invokeFn),
                invoke: /** @type {any} */ (deps.rawInvoke ?? deps.invoke),
            }).materializeUploadFile;
        const fileInfo = await materializeUploadFile(file, {
            kind: 'worldinfo-import',
            preferredName: originalFilename,
        });
        try {
            result = await invokeFn('import_world_info', {
                dto: {
                    file_path: fileInfo.filePath,
                    original_filename: originalFilename,
                    converted_data: null,
                },
            });
        } finally {
            await fileInfo.cleanup();
        }
    }

    invalidateAll('get_sillytavern_settings');
    return result || {};
}
