import { getChatBackups, deleteChatBackup, openChatBackupDownloadStream } from '../../../scripts/tauri/ipc/backups-ipc.js';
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
            return jsonResponse(await getChatBackups(body ?? {}, { invoke: context.safeInvoke }));
        } catch (error) {
            console.error('Failed to list chat backups:', error);
            return textResponse('Internal Server Error', 500);
        }
    });

    router.post('/api/backups/chat/delete', async ({ body }) => {
        const name = String(body?.name || '').trim();
        if (!name) return textResponse('Bad Request', 400);
        try {
            await deleteChatBackup(name, { invoke: context.safeInvoke });
            return textResponse('OK');
        } catch (error) {
            return backupMutationError(error, 'Failed to delete chat backup:', textResponse);
        }
    });

    router.post('/api/backups/chat/download', async ({ body }) => {
        const name = String(body?.name || '').trim();
        if (!name) return textResponse('Bad Request', 400);
        try {
            const stream = await openChatBackupDownloadStream(name, { invoke: context.invokeTransport });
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
