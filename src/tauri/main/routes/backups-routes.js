import { commandErrorStatus } from '../../../scripts/util/command-error-utils.js';
import { sanitizeAttachmentFileName } from '../binary-utils.js';
import { streamResponse } from '../http-utils.js';

function backupMutationError(error, label, textResponse) {
    const status = commandErrorStatus(error);
    if (status === 404) return textResponse('Not Found', 404);
    if (status === 400) return textResponse('Bad Request', 400);
    console.error(label, error);
    return textResponse('Internal Server Error', 500);
}

export function registerBackupsRoutes(router, context, { jsonResponse, textResponse }) {
    router.post('/api/backups/chat/get', async ({ body }) => {
        try {
            if (body?.detail === 'catalog') {
                const entries = await context.safeInvoke('list_chat_backup_catalog');
                const catalog = Array.isArray(entries)
                    ? entries.map(entry => ({
                        file_name: context.ensureJsonl(entry.file_name || ''),
                        file_size: context.formatFileSize(entry.stored_size),
                        backup_date: Number(entry.backup_date || 0),
                        ...(Number.isInteger(entry.message_count) ? { message_count: entry.message_count } : {}),
                    }))
                    : [];
                return jsonResponse(catalog);
            }

            const backups = await context.safeInvoke('list_chat_backups');
            const mapped = Array.isArray(backups)
                ? backups.map(entry => ({
                    file_name: context.ensureJsonl(entry.file_name || ''),
                    file_size: context.formatFileSize(entry.file_size),
                    chat_items: Number(entry.message_count || 0),
                    message_count: Number(entry.message_count || 0),
                    preview_message: String(entry.preview || ''),
                    last_mes: Number(entry.date || 0),
                }))
                : [];
            return jsonResponse(mapped);
        } catch (error) {
            console.error('Failed to list chat backups:', error);
            return textResponse('Internal Server Error', 500);
        }
    });

    router.post('/api/backups/chat/delete', async ({ body }) => {
        const name = String(body?.name || '').trim();
        if (!name) return textResponse('Bad Request', 400);
        try {
            await context.safeInvoke('delete_chat_backup', { name });
            return textResponse('OK');
        } catch (error) {
            return backupMutationError(error, 'Failed to delete chat backup:', textResponse);
        }
    });

    router.post('/api/backups/chat/download', async ({ body }) => {
        const name = String(body?.name || '').trim();
        if (!name) return textResponse('Bad Request', 400);
        try {
            if (typeof context.createChatBackupDownloadStream !== 'function') {
                throw new Error('Chat backup download stream service is unavailable');
            }
            const stream = await context.createChatBackupDownloadStream(name);
            const fileName = sanitizeAttachmentFileName(name, 'chat_backup.jsonl');
            return streamResponse(stream, {
                status: 200,
                headers: {
                    'Content-Type': 'application/octet-stream',
                    'Content-Disposition': `attachment; filename="${encodeURI(fileName)}"`,
                },
            });
        } catch (error) {
            return backupMutationError(error, 'Failed to download chat backup:', textResponse);
        }
    });
}
