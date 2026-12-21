import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { getInvalidatedCacheCommands } from '../kernel/invokes/invoke-policies.js';
import { registerPostShims } from './route-helpers.js';

function parseJobId(value) {
    const jobId = String(value || '').trim();
    return jobId || '';
}

export function registerExtensionRoutes(router, context, responses) {
    const { jsonResponse } = responses;
    const invalidateExtensions = () => context.invalidateInvokeAll?.('get_extensions');

    router.all('/api/extensions/discover', async () => {
        const extensions = await context.safeInvoke('get_extensions');
        return jsonResponse(extensions.map(extension => ({
            name: extension.name,
            type: String(extension.extension_type || 'local').toLowerCase(),
        })));
    });

    const extensionRef = ({ body }) => ({
        extensionName: body?.extensionName || '',
        global: Boolean(body?.global),
    });

    registerPostShims(router, context, responses, [
        {
            path: '/api/extensions/install',
            command: 'install_extension',
            args: ({ body }) => ({
                url: body?.url || '',
                global: Boolean(body?.global),
                branch: typeof body?.branch === 'string' && body.branch.trim() ? body.branch.trim() : null,
                locale: getSillyTavernLocale(),
            }),
            after: invalidateExtensions,
            map: (result, { body }) => ({
                display_name: result?.display_name || body?.url || 'Extension',
                author: result?.author || 'Unknown',
                version: result?.version || '0.0.0',
                extensionPath: result?.extension_path || '',
                folderName: result?.folder_name || '',
            }),
        },
        {
            path: '/api/extensions/update',
            command: 'update_extension',
            args: extensionRef,
            after: invalidateExtensions,
            map: result => ({
                isUpToDate: Boolean(result?.is_up_to_date),
                shortCommitHash: result?.short_commit_hash || 'unknown',
            }),
        },
        { path: '/api/extensions/delete', command: 'delete_extension', args: extensionRef, after: invalidateExtensions, ok: true },
        {
            path: '/api/extensions/version',
            command: 'get_extension_version',
            args: extensionRef,
            map: result => ({
                currentBranchName: result?.current_branch_name ?? '',
                currentCommitHash: result?.current_commit_hash ?? '',
                isUpToDate: Boolean(result?.is_up_to_date),
                remoteUrl: result?.remote_url ?? '',
            }),
        },
        {
            path: '/api/extensions/move',
            command: 'move_extension',
            args: ({ body }) => ({
                extensionName: body?.extensionName || '',
                source: body?.source || 'local',
                destination: body?.destination || 'global',
            }),
            after: invalidateExtensions,
            ok: true,
        },
        { path: '/api/extensions/branches', command: 'get_extension_branches', args: extensionRef },
        {
            path: '/api/extensions/switch',
            command: 'switch_extension_branch',
            args: ({ body }) => ({ ...extensionRef({ body }), branch: body?.branch || '' }),
            after: invalidateExtensions,
            response: () => new Response(null, { status: 204 }),
        },
    ]);

    // Thin compatibility shims for `/api/extensions/data-migration/*` delegating to native archive IPC commands.
    router.post('/api/extensions/data-migration/import', async () => {
        const result = await context.safeInvoke('import_data_archive_from_picker');
        for (const target of getInvalidatedCacheCommands('import_data_archive_from_picker')) {
            context.invalidateInvokeAll?.(target);
        }
        return jsonResponse({ ok: true, ...result });
    });

    router.post('/api/extensions/data-migration/export', async () => {
        const jobId = parseJobId(await context.safeInvoke('start_export_data_archive'));
        if (!jobId) {
            return jsonResponse({ error: 'Export job id is missing' }, 500);
        }
        return jsonResponse({ ok: true, job_id: jobId });
    });

    router.post('/api/extensions/data-migration/export/save', async ({ body }) => {
        const jobId = parseJobId(body?.job_id);
        if (!jobId) {
            return jsonResponse({ error: 'Missing job id' }, 400);
        }
        const result = await context.safeInvoke('save_export_data_archive', { job_id: jobId });
        return jsonResponse({ ok: true, delivered: result.delivered });
    });

    router.get('/api/extensions/data-migration/job', async ({ url }) => {
        const jobId = parseJobId(url?.searchParams?.get('id'));
        if (!jobId) {
            return jsonResponse({ error: 'Missing job id' }, 400);
        }
        const status = await context.safeInvoke('get_data_archive_job_status', { job_id: jobId });
        return jsonResponse(status || {});
    });

    router.post('/api/extensions/data-migration/job/cancel', async ({ body }) => {
        const jobId = parseJobId(body?.job_id);
        if (!jobId) {
            return jsonResponse({ error: 'Missing job id' }, 400);
        }
        await context.safeInvoke('cancel_data_archive_job', { job_id: jobId });
        return jsonResponse({ ok: true });
    });
}
