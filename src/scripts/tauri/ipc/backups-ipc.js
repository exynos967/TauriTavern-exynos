// @ts-check

import { ensureJsonl, formatFileSize } from '../../../tauri/main/kernel/chat-utils.js';
import { createByteStreamService, readStreamToBlob } from '../../../tauri/main/services/files/byte-stream-service.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * @typedef {{
 *   invoke?: ((command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>) | undefined;
 *   ensureJsonl?: ((fileName: unknown) => string) | undefined;
 *   formatFileSize?: ((value: any) => string) | undefined;
 * }} BackupsIpcDeps
 */

/**
 * Lists chat backups either as metadata-only catalog entries (`detail: 'catalog'`)
 * or legacy preview entries.
 *
 * @param {{ detail?: string | undefined }} [options]
 * @param {BackupsIpcDeps} [deps]
 * @returns {Promise<Array<Record<string, any>>>}
 */
export async function getChatBackups(options = {}, deps = {}) {
    const invokeFn = deps.invoke ?? hostInvoke;
    const ensureName = deps.ensureJsonl ?? ensureJsonl;
    const formatSize = deps.formatFileSize ?? formatFileSize;

    if (options?.detail === 'catalog') {
        const entries = await invokeFn('list_chat_backup_catalog');
        return Array.isArray(entries)
            ? entries.map(entry => ({
                file_name: ensureName(entry.file_name || ''),
                file_size: formatSize(entry.stored_size),
                backup_date: Number(entry.backup_date || 0),
                ...(Number.isInteger(entry.message_count) ? { message_count: entry.message_count } : {}),
            }))
            : [];
    }

    const backups = await invokeFn('list_chat_backups');
    return Array.isArray(backups)
        ? backups.map(entry => ({
            file_name: ensureName(entry.file_name || ''),
            file_size: formatSize(entry.file_size),
            chat_items: Number(entry.message_count || 0),
            message_count: Number(entry.message_count || 0),
            preview_message: String(entry.preview || ''),
            last_mes: Number(entry.date || 0),
        }))
        : [];
}

/**
 * Deletes a chat backup file by name.
 *
 * @param {string} name
 * @param {Pick<BackupsIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<void>}
 */
export async function deleteChatBackup(name, deps = {}) {
    const trimmed = String(name || '').trim();
    if (!trimmed) {
        throw new Error('Chat backup name is required');
    }
    const invokeFn = deps.invoke ?? hostInvoke;
    await invokeFn('delete_chat_backup', { name: trimmed });
}

/**
 * Opens a host byte stream for downloading a chat backup.
 *
 * @param {string} name
 * @param {Pick<BackupsIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<ReadableStream<Uint8Array>>}
 */
export async function openChatBackupDownloadStream(name, deps = {}) {
    const trimmed = String(name || '').trim();
    if (!trimmed) {
        throw new Error('Chat backup name is required');
    }
    const invokeFn = deps.invoke ?? hostInvoke;
    const { createChatBackupDownloadStream } = createByteStreamService({ invoke: invokeFn });
    return createChatBackupDownloadStream(trimmed);
}

/**
 * Downloads a chat backup into a `Blob` via host byte-stream IPC.
 *
 * @param {string} name
 * @param {Pick<BackupsIpcDeps, 'invoke'>} [deps]
 * @returns {Promise<Blob>}
 */
export async function downloadChatBackupBlob(name, deps = {}) {
    const stream = await openChatBackupDownloadStream(name, deps);
    return readStreamToBlob(stream, 'application/octet-stream');
}
