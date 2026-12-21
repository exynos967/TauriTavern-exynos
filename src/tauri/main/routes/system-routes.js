import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';
import { flushGlobalVariables } from '../../../scripts/tauri/setting/global-variables-persistence.js';
import { flushLifecycleState } from '../services/lifecycle/lifecycle-flush-service.js';

async function flushBeforeBackup(reason) {
    await flushLifecycleState(reason);
    await flushGlobalVariables(reason);
}

export function registerSystemRoutes(router, context, { jsonResponse, ownedJsonResponse }) {
    const respondOwned = ownedJsonResponse ?? jsonResponse;

    router.all('/csrf-token', async () => jsonResponse({ token: 'tauri-dummy-token' }));

    router.all('/version', async () => jsonResponse(await context.safeInvoke('get_client_version')));

    router.all('/api/ping', async () => jsonResponse({ result: 'ok' }));

    router.all('/api/modules', async () => jsonResponse([]));

    router.post('/api/bootstrap', async () => {
        const snapshot = await context.safeInvoke('get_bootstrap_metadata');
        if (snapshot.secret_state !== undefined && snapshot.secret_state !== null) {
            context.invokeBroker.prime('secret_handle', { request: { action: 'read_state' } }, snapshot.secret_state);
        }
        return respondOwned({
            ...snapshot,
            characters: snapshot.characters.map(character => context.normalizeCharacter(character)),
        });
    });

    router.post('/api/users/backup', async ({ body }) => {
        const handle = String(body?.handle || '').trim();
        if (!handle) {
            return jsonResponse({ error: 'Bad request: User handle is required for backup' }, 400);
        }
        try {
            await flushBeforeBackup('backup:users');
            const result = await context.safeInvoke('export_user_backup_archive', { handle });
            return jsonResponse({ ok: true, delivered: result.delivered, includes_secrets: result.includes_secrets });
        } catch (error) {
            const resolved = commandErrorResponse(error);
            return jsonResponse({ error: resolved.body }, resolved.status);
        }
    });

    // The host owns /api/: endpoints without a route answer the standard unsupported-endpoint 404.
    router.all('/api/*', () => null);
}
