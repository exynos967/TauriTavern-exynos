import { getCsrfToken, pingBackend } from '../../../scripts/tauri/ipc/system-ipc.js';
import { exportUserBackupArchive } from '../../../scripts/tauri/ipc/archive-export-ipc.js';
import { postJson } from './route-helpers.js';

export function registerSystemRoutes(router, context, { jsonResponse }) {
    router.get('/version', async () => jsonResponse(await context.safeInvoke('get_client_version')));
    router.get('/csrf-token', () => jsonResponse(getCsrfToken()));
    postJson(router, '/api/', {
        ping: pingBackend,
        modules: () => [],
        'users/backup': body => exportUserBackupArchive(body.handle, context.safeInvoke),
    });
}
